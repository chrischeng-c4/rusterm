# Tab Inspector: Technical Document and Design

This document specifies the Tab Inspector, the right-hand panel that shows the state of the selected tab. It covers issues #63 (panel and overview), #64 (Processes page), #65 (pull request line) and #75 (Start Claude with a session name). Each part is marked:

- **Today**: the code does this now. The file and type are named.
- **Planned**: no code yet. The text says what will be built.
- **Open**: the issue and the code disagree, or a decision is still needed. Each open item is also reported to the console session.

Profiles and the sign-in method are left out of this original spec; profiles shipped in merged PR #66.

> **Approved.** The owner approved the six new artboards listed in section 10 on 2026-12-19. Condition: the top edge of the panel is at the level of the context row, as in the approved `Main-inspector`, and not lower as in the new artboards. The window code follows that rule.
>
> **Update (#501, approved 2026-12-29; #539, approved 2027-01-01).** Canonical design in Folio `Rusterm Design`: `design-rusterm-ask-inspector-501` (`v1`, approved HTML SHA-256 prefix `6d3cdc48`); related designs `design-rusterm-ask-flow-466` (`v1`) and `design-rusterm-ask-forward-499` (`v1`). On **2027-01-01**, the owner replaced the page bar with one column of foldable sections (`Overview`, `Processes`, `Questions`, and later `Messages` and `Loops`); see [inspector-questions.md](inspector-questions.md). Each section gates its own reader (`ChangesWorker`, `PullWorker`, and waiting-message tick follow `Overview`; `Processes` detail follows `Processes`), so multiple unfolded sections can read at once while folded sections read nothing. Below 60 columns, `#501` replaces the disabled narrow button with an on-demand right-side overlay (`⌘I` enabled, no PTY resize, `Return` + `Close` header buttons), wired in `src/view.rs`, `src/inspector.rs`, and `src/lib.rs`.

### State of #63

The panel part of #63 is in the code (`src/inspector.rs`). Where the sections below say **Planned** for a part of #63, read them with this list:

- **Done**: the panel (320 px), the button in the context row, `⌘I`, the close button, the status line with the elapsed time, the task, sub-tasks, changes, resources and Auto-Ask, the saved `inspector_open`, and the hiding below 60 columns. The elapsed time is `Session.status_since`; `Session.reported` says whether there is a report.
- **Elapsed time after a re-attach**: `rustermd` keeps no time of the state change, so the time counts from the re-attach.
- **Narrow window**: the docked panel shows from a window width of 1116 px at the default 13 px font. A cell is counted as 0.6 of the font size. Below that, `⌘I` and the context row button open a temporary right-side overlay without resizing the PTY (#501, `src/inspector.rs`, `src/view.rs`, `src/lib.rs`).
- **Context row**: it keeps the path (its start is cut when there is no room), the branch and the button. The program, the session name, the number of active commands, the process totals, the OSC 7501 state, task, progress and sub-tasks, and the Auto-Ask pill are in the panel. "Back to Terminal" is at the top of the telemetry panel. The lifecycle words at the right end are gone: the tab icon and the notices of the terminal area show the same.
- **Auto-Ask** is in the panel of shell tabs too, because it is the way to the tab settings.
- **Not done**: the polite live region of the status line (6.4). Surface has no API for it.
- **Changes line**: git runs on a thread of its own, only for the shown folder and only while the line can be seen (section 2.2), at most once in 10 seconds, with a time limit of 10 seconds and without external helpers. It counts against `HEAD`. A folder without changes or without a repository has no line. A count that fails is no count (#245, section 2.1).
- **Not in #63**, done later: "Start Claude" and "Resume recent session" (#75, section 4), the Processes page (#64, section 3.1.6) and the pull request line (#65, section 3.2).

## 1. What the Inspector shows

The Inspector is a 320 px panel at the right of the terminal. It opens and closes with a button in the context row and with `⌘I`. The context row keeps the path, the branch and the Inspector button. Other items move into the panel (#63). **Today**: `context_row` (`src/view.rs:1762`) draws only the path, the branch and the button.

Every panel has one status line at the top, in the same place for every state, with the time since the state began. For a shell tab, the status line and the pages are not shown (section 1.3).

### 1.1 Agent tab (Claude Code, Codex, agy)

| Part | Content | Source today | Status |
|---|---|---|---|
| Status line | State label and elapsed time | `Session.status` (`src/lib.rs`, `Status` at line 113) | Label **today** in `shown_state` (`src/lib.rs:165`). Elapsed time **today**: `Session.status_since` (`src/lib.rs:545`), shown by `status_line` (`src/inspector.rs:446`) |
| Overview: task | Task title, detail, progress | `Session.task_title`, `task_message`, `progress` (`src/lib.rs` around lines 391–401) | **Today** |
| Overview: subtasks | Count of active sub-task records | `Session.subtasks` | **Today** |
| Overview: changes | `5 files +120 -34` | `worktree_diff::inspect` (`src/worktree_diff.rs:91`) returns `WorktreeDiff` | **Today**: `ChangesWorker` (`src/inspector.rs:223`) counts it on its own thread, and `changes` (`src/inspector.rs:573`) draws the line |
| Overview: resources | Processes, CPU, memory of the tab | `SessionMetrics` (`src/sys_metrics.rs:54`) | Totals **today** (`telemetry_view.rs` shows them). Inspector line **today** (`resources`, `src/inspector.rs:603`) |
| Overview: model, context, cost | Claude Code only: the model and effort, how full the context is, and the cost or the tokens of the conversation. Between sub-tasks and changes | `src/context_usage.rs`, described in [context-usage.md](context-usage.md) | #209, in 0.8.0. The percentage and the cost come with 0.8.1 |
| Status line | The state of the agent, one line at the top. Every state is shown in `Main-status-line` | `Session.status` | see 1.3 |
| Overview: pull request | PR or MR of the branch: number, title, review and checks, in words. Placed last in the Overview, below Resources. Its heading shows only when a line exists | `src/pull_line.rs` (`section`), lookup in `src/pull_request.rs` | **Today** for agent tabs (#65, section 3.2). Not for shell tabs |
| Processes page | Commands, time, CPU, memory, ports | `src/process_page.rs`, rows from `Sessions::processes` | **Today** (#64, section 3.1) |

### 1.2 Shell tab

Shell tabs have no status line and no pages (#63). Their content is:

- **Start agent**: a "Start Claude" button with a session name field (#75, section 4). **Today** (`src/start_claude.rs`, `src/start_claude_view.rs`).
- **Resume recent session**: one line per recent Claude Code session of the folder (#75, section 4.4). **Today.**
- **Changes**: one line, as above. **Today** (#82).
- **Resources**: total processes, CPU and memory of the tab. **Today** as an Inspector line (`resources`, `src/inspector.rs:603`).

A shell tab changes to the agent content when an agent starts in it (#63, criterion 8). This comes from the OSC 7501 report (section 2).

### 1.3 States

`Today` means the code can produce the state now. `Planned` means it is part of the work listed in the issues.

| State | Meaning and source | What the Inspector shows | Artboard | Status |
|---|---|---|---|---|
| **waiting** | Agent blocked: `State::Blocked` in `src/terminal/status.rs:34` becomes `Status::Waiting`. Block kind `Permission`, `Question` or `Auth` (`BlockKind`, `src/terminal/status.rs:52`) | Amber status line: `Waiting for permission`, `Waiting for reply` (question) or `Waiting for sign-in`, with elapsed time | `Main-status-line`, `Main-inspector` | Today, with elapsed time. The label for `Auth` is `Waiting for sign-in` (section 9) |
| **running** | `State::Working` becomes `Status::Running` | Status line "Running", with elapsed time | `Main-status-line` | Today, with elapsed time |
| **done** | `State::Done` becomes `Status::Done` | Status line "Done", with elapsed time | `Main-status-line` | Today, with elapsed time |
| **failed** | `State::Error` becomes `Status::Failed` | Red label with the task message | `Main-status-line`, `Main-agents-failed` (now on Archive), `Shell/Failed-agent` (title "Failed agent state") | Today. Inspector content of these two artboards not checked line by line |
| **idle** | `State::Idle` becomes `Status::Idle` | Status line "Idle", no elapsed time | `Main-status-line` | Today for the state |
| **no report** | The tab has no OSC 7501 report. Decided: no status line and no invented state. The panel shows the shell content, and a process that ended is shown by the terminal area as today | No status line | `Main-status-line` (state 8) | **Change**: today `shown_state` (`src/lib.rs:165`) gives `Status::Idle`, or `Status::Done` after a successful exit. The code must stop that |
| **narrow window** | Decided: the terminal would get fewer than 60 columns at the current font size. The docked panel hides and the terminal keeps the width. No fixed window width is used. At 1280 px with the default font the panel is visible | Docked panel hidden; `#501` enables `⌘I` and the context row button to open a temporary right-side overlay without resizing the PTY (`src/inspector.rs`, `src/view.rs`, `src/lib.rs`) | `Main-narrow` (pre-`#501` historical artboard) | Hiding **today** (`MIN_COLUMNS` = 60, `src/inspector.rs:45`). Narrow overlay **today** (`#501`) |
| **missing tool** | `gh` or `glab` is not installed: `Quiet(ToolMissing)` (#65, criterion 4) | One quiet line in the Overview, in the pull request section: "gh is not installed. Pull request status is unavailable." Not an error color | `Main-pr-line` (card 5) | **Today** (window part of #65) |
| **offline** | No network, or the host does not answer | One quiet line, the rest of the panel keeps working: "No connection to the host. Pull request status is unavailable." | none new (same line as missing tool) | **Today**. Wording decided (see 3.2) |
| **signed out** | `gh` or `glab` has no session for the host | One quiet line: "Not signed in to gh. Pull request status is unavailable." (`glab` for GitLab) | none new | **Today**. Wording decided (see 3.2) |

Shell tab states that already exist in the design: `Shell/Shell-fallback` (rush not found, the tab uses zsh), `Shell/Shell-failed` (shell did not start), `Shell/Shell-exited` (shell ended). The behavior is **today** as described in `README.md` ("重新啟動之後" and "分頁列" sections: exit code shown, error shown when the start fails, fallback notice when rush is missing).

## 2. Where each value comes from today

| Value | Module and type | Refresh | Status |
|---|---|---|---|
| Folder and branch of a tab | `Session.folder`, `Session.branch` (`src/lib.rs`); branch from `git_head::branch_for` (`src/git_head.rs`) | Polled by the live thread every loop in `src/live.rs` (around line 296) | Today |
| Program kind and status | `ProgramStatus` (`src/terminal/status.rs:70`), read from OSC 7501 and turned into `Program` and `Status` by `shown_state` (`src/lib.rs:165`) | On each OSC 7501 report | Today |
| Block kind | `BlockKind` (`src/terminal/status.rs:52`), `Session.block_kind` | On each report | Today |
| Task title, detail, summary, progress | `Session.task_title`, `task_message`, `task_summary`, `progress`; `shown_summary` (`src/lib.rs`) | On each report | Today |
| Sub-task count | `ProgramStatus` sub-task records, `Session.subtasks` | On each report | Today |
| Time since the state began | `Session.status_since: Instant`, set only when the `Status` value changes (`src/sessions.rs:436`, `src/lib.rs:395`) | Set on each change of status (#63, criterion 3) | Today |
| Claude Code session id and name | `ClaudeSessionInfo { id, name }` (`src/claude_session.rs:27`) from `~/.claude/sessions/<pid>.json`, via `claude_session::for_process_tree` (`src/claude_session.rs:53`); stored in `Session.claude_session_id` and `Session.session_name` | Every poll in `src/live.rs` (around line 303) for a tab in this window; for a tab backed by `rustermd`, each pass of `src/claude_scan.rs` (see 3.1.0) | Today |
| Resources of a tab | `SysMetricsSampler` (`src/sys_metrics.rs:795`) with `SAMPLE_INTERVAL` = 2.0 s (`src/sys_metrics.rs:19`), `aggregate_session_trees` (`src/sys_metrics.rs:191`) giving `SessionMetrics { procs, cpu_pct, rss_bytes }`. Started in `src/sessions.rs:255` | Every 2.0 s, background thread `rusterm-sys-metrics` | Today |
| Changed files | `worktree_diff::inspect(dir, DiffBase)` (`src/worktree_diff.rs:91`) returns `WorktreeDiff` | Called by `ChangesWorker` (`src/inspector.rs:223`) for the shown folder, on its own thread. A failed count: section 2.1 | Today (#82, #245) |
| Telemetry panel gate | `telemetry_open` (`src/lib.rs:868`), toggled at `src/lib.rs:3910`, forwarded to `sessions.set_telemetry_open` and to the daemon (`DaemonState::set_telemetry_open`, `src/daemon.rs:931`; `DaemonClient::set_telemetry_open`, `src/daemon_client.rs:329`) | On toggle | Today. The same pattern is the precedent for gating the Processes page (section 3.1) |
| Per-tab stable id | `RUSTERM_TAB_ID` (`src/tab_id.rs`), `SavedTab.tab_id` (`src/store.rs:133`) | Created once per tab | Today (see section 9 on #57) |
| Shell prompt mark | OSC 133 `A` (prompt start) is parsed in `src/terminal/status.rs:250` | On each prompt | Parser today. Whether rush emits it: to confirm |

### 2.1 A count of the changed files that fails (#245)

A count is several `git` calls, and a number is only right when all of them worked. `worktree_diff::inspect` therefore has three answers:

| Answer | When | The line |
|---|---|---|
| A count | Every step worked | Shows it. No line when nothing is changed |
| `CountError::NoRepository` | The folder is gone, is no repository, or is a repository without a working tree | No line |
| `CountError::Failed` | A step failed, gave more than 8 MiB, or the 10 seconds for all steps together were over. This includes the reading of the new files for their lines | Stays as it is |

- **No commit yet.** Such a repository has no `HEAD` to compare with. That is not a failure: its new files are counted, and files that are already staged are not. `HEAD` counts as "no commit yet" only when it names a branch and that branch has no commit. A branch that git cannot read is a failure.
- **What is kept.** The last good count of the same folder, in memory only. Each folder has its own, so another tab or another folder never shows it. It is dropped when the folder is no repository any more, and when a count fails and the folder at that path is another one than at the last good count (it was removed and made again).
- **For how long.** Until the next good count, without an end. The count is tried again every 10 seconds while the folder is shown. When it keeps failing, the old number stays, and nothing on the screen says that it is old. A folder that never had a good count has no line.
- **Why not remove the line.** A busy Mac makes a step late now and then. The line would go and come back, and that says "no changes" about a folder that has some.

### 2.2 The `git` calls of one count (#449)

A count starts `git` three times. Each call is `git -C <folder> --no-pager --no-optional-locks -c core.fsmonitor=false -c core.hooksPath=/dev/null` and then:

| Order | Call | For |
|---|---|---|
| 1 | `config --includes --show-scope --name-only -z --get-regexp '^(filter\.\|core\.worktree$)'` | The filters to switch off, and whether call 2 can be trusted |
| 2 | `ls-files --others --exclude-standard -z` | The new files, and whether there is a repository |
| 3 | `diff --no-ext-diff --no-textconv --ignore-submodules=dirty -M --raw --numstat -z HEAD --` | The kind and the lines of each tracked file |

These are plain forms, so that Rush can take them over (#447). `-c` options and the environment (no lock, pager, prompt or transport; filters set to nothing) are part of each call.

- **Names are read with `-z`.** Without it git quotes a name that is not ASCII, and the file of that name is not found, so its lines were not counted. With `-z` a name is as it is, with spaces, tabs, quotes and line breaks.
- **A renamed file is one file.** `--raw` and `--numstat` of the same call both give the old and the new name, and the new one counts. `-M` is given, so the answer does not depend on `diff.renames`. A file that was renamed and changed so much that git does not see a rename is one deleted and one added file. Two separate calls read the new name in two forms (`new.txt` and `{old => new}.txt`) and counted such a file twice.
- **No repository.** Call 2 ends with an error where there is no repository or no working tree. Only then is `rev-parse --is-inside-work-tree` asked, and only its own word "no" or "not a git repository" counts as no repository; every other answer is a failure. So a failure of `ls-files` is never mistaken for a folder without a repository.
- **A working tree somewhere else.** With `core.worktree` pointing outside the folder, call 2 succeeds and lists the files of that other tree. So when call 1 finds `core.worktree`, `rev-parse` is asked too. A submodule sets it, and costs one start more.
- **Call 1 is made for each count.** It decides which filters are switched off. A change of the configuration between two counts (in the repository, in a file that it includes, or in a file of a worktree) cannot be seen without reading it, so no answer is kept.
- **A repository without a commit** costs two calls more (`rev-parse --verify --quiet HEAD`, `symbolic-ref --quiet HEAD`), after call 3 has failed.

### 2.3 No count while nobody can see it (#449)

A count is made only when the line can be seen:

- the Inspector is open and the window is wide enough,
- its page shows the line: the Overview of an agent tab, or a shell tab,
- macOS does not say that no part of a window of the app can be seen (`src/seen.rs`, as for [the screen of the tab in view](window-and-rustermd.md#a-window-that-nobody-sees-329)).

When the line can be seen again, a count that is older than 10 seconds is made at once. **Limit:** a key in the terminal does not tell the count that the window is in use, so when macOS loses its "seen" message the old number stays until macOS says it again (it does when the app becomes active).

## 3. Data contract for the background parts

The window only reads snapshots. The background parts run on their own threads and send results over a channel. Each send wakes the window through the `wake` handle that the app already receives (`live_app`, `src/main.rs`; the wake rate is limited by `src/wake.rs`). A slow request never blocks the window or the terminal (#65, criterion 6).

### 3.1 Process list (#64): data contract

The data part is in `src/processes.rs` (types, the tracker, the macOS reads). The window part is in `src/process_page.rs` (section 3.1.6). The walk of the tree is the sampler's walk (`ProcTree` in `src/sys_metrics.rs`). Nothing runs a second walk.

```rust
// src/processes.rs
pub(crate) struct ProcessRow {
    pub pid: u32,
    pub ppid: u32,
    pub command: String,      // secrets already masked (3.1.3); empty when not read
    pub started_us: u64,      // kernel start time, Unix microseconds; (pid, started_us) identifies a process
    pub cpu_pct: f32,
    pub rss_bytes: u64,
    pub ports: Vec<u16>,      // TCP ports in LISTEN state; empty when not read
    pub origin: RowOrigin,    // InTree | Detached | RushRun
}

pub(crate) struct TabProcesses {
    pub tab_id: String,       // RUSTERM_TAB_ID, not RUSTERM_SESSION_ID
    pub detailed: bool,       // whether command text and ports were read this tick
    pub rows: Vec<ProcessRow>,
}
```

Differences from the first proposal: the start time is a `u64` of Unix microseconds, because the kernel gives wall-clock time and it is needed for the identity of a process. `Instant` cannot be derived from it. The running time is `now` minus that value.

**Key.** The key is `tab_id`. `RUSTERM_TAB_ID` does not change across restarts. `RUSTERM_SESSION_ID` can change.

**Where the work runs.** The window process walks the tree, also when it is attached to `rustermd`. The daemon gives only the pid of each tab's shell (`DaemonSessionTransport::pid`), so the daemon protocol does not change. Each tab is a root in `SysMetricsSampler::set_process_roots`. The tab id of each session is recorded in `Sessions` where the session is created or re-attached, and removed when the tab is closed (`hard_close`).

**3.1.0 Claude session of a tab backed by `rustermd`.** A tab that `rustermd` runs has no terminal in the window, so `src/live.rs` does not look for its session. `src/claude_scan.rs` does, for all such tabs at once. One pass asks `rustermd` once for the shell pid of every session (`status`), reads the process table once, and checks the tree of every shell that runs (`claude_session::detect_trees`), reading each session file at most once. A pass runs on the shared timer thread, never on the UI thread, at most once each second (`SCAN_INTERVAL`). A burst of requests is one pass, and a request that comes during the interval is served by one more pass after it, so a change right after the last output is still seen.

- A pass is requested when a daemon tab wakes (output or status), and when a tab is created or attached.
- A pass with no session file in `~/.claude/sessions` walks nothing.
- The process table comes from one call (`sysctl` with `KERN_PROC_ALL`) and not from one question for each process: 1.0 ms instead of 9.0 ms with 2100 processes. A process that has begun to exit is asked on its own, because the call still lists it when a question does not find it any more. Processes of other users and those that have ended are left out, because the single questions do not give them either, and what the scan finds must not depend on how the table was read. When the answer does not have the expected form, or this process is not in it as expected, the processes are asked one by one as before.
- The map from a process to its children is built once in a pass, for all tabs and all profiles.
- A session file is read again only when its size, its times of change or its place on the disk differ, or when it was changed in the last 2 s: two writes that close can carry the same time. Whether an earlier process with the same id left the file is asked in every pass, because that depends on the processes and not on the file. A file that could not be read is always tried again. What was read in the folder of a profile that no tab uses any more stays in memory until the window ends; that is one small text for each session file.
- The arguments of a process are not kept. A process can start another program under the same id.
- Every 5 s a pass is also made without a wake, only when something changed. A wake within 5 s of the last walk with nothing changed walks nothing; a skipped wake is tried once more when that time is up. The pass of the timer also walks, with nothing changed, when the last walk is 5 s old and a transcript that was read has grown since. Changed is: a session file; the list of tabs; what the end of a transcript says that was read (a move, or no longer one), not only that the file grew; and a process of the last walk that had a session file and has ended, or whose id another process has now. That last one is one question for each session file (the start of the process, with its id). A tab that could not be told is looked at again each time.
- An agent at work makes its transcript grow all the time. Without the two rules above the processes were walked every second for that, about 60 times a minute with 5 agents at work, and 12 times now (#453). The price: `claude attach` writes no file, neither when it starts nor when it ends, so both are seen within 5 s of awake time, also when other agents are at work and no tab wakes the window.
- A conversation that was moved to a background session is followed by the `continued-in` record at the end of its transcript (at most 4 MiB from the end, 8 moves). The module doc of `src/claude_session.rs` lists what was checked.
- The session folder that cannot be listed, and a session file that is not a regular file of at most 1 MiB, count as unreadable.
- A pass whose process table cannot be read changes no tab, and the next one tries again.
- A tab whose session file cannot be read keeps the id it has (`Detection::Unknown`).
- The session file of a killed Claude counts while its process id is free, because the names and jobs of background conversations need it. A command of a tab can get that id between the read of the files and the read of the process table. So the one process whose file would give a tab its conversation is asked for its start again after the table was read. If it cannot be asked, or its start does not fit the file, the tab keeps the id it has (`Detection::Unknown`), and the next pass decides. A tab whose terminal runs in the window itself (`src/live.rs`) has no such answer and shows no conversation until its next read, as for a file that cannot be read. Only output of the tab asks for that read, so a silent tab is not read again until it prints something. A start of 0 means that the system did not say it, and counts as a process that cannot be asked. This is one question for each tab with a Claude, not another look at the process table.
- A tab whose shell has no Claude session under it is cleared (`Detection::Gone`). This is the end of Claude by the user.
- **A tab whose shell has ended** stays in the list of `rustermd`, with the process id that the shell had. macOS can give that id to another process, for example to the shell of a new tab, and a Claude below it is genuine. So a pass does not look for processes of an ended shell, and never gives its tab a conversation:
  - The tab is cleared, as a shell without Claude is.
  - It keeps what it has while there is a session file with the old process id: a killed Claude that ran in place of the shell (`exec claude`) leaves one. A file of a background job does not count. It also keeps it while the session folder cannot be listed.
  - Only the folder that cannot be listed is tried again. In the other cases the pass is complete, so an ended tab does not make the timed passes read the process table.
  - Limit: a shell that ends after `rustermd` was asked and before the process table is read counts as running in that pass. The end of the shell asks for another pass.
- A tab that is hidden is covered too. The scanner forgets a tab once the window has dropped it.
- **Stop and lost daemon.** When `rustermd` cannot be asked, a pass changes nothing. The window also keeps the Claude values of its tabs while the daemon is unreachable (a question failed with a connection error, see `daemon_gone`) or while the window stops all (`quit_confirmed`). The shells end with the daemon, and that is not Claude ending. Stop all, a lost daemon, and a Mac restart that ends `rustermd` are therefore not saved as "no Claude session".
- Limit: a `claude attach` in a tab that prints nothing more, which writes no file, is seen within 5 s while the transcript of any tab grows, and else at the tab's next output or its next attach. An ending shell with a daemon that is still up clears the id through the rule for a tab whose shell has ended.
- Limit: this covers tabs of a `rustermd` only. A tab of the window's own process (no daemon) keeps the rule of section 3.1.

**3.1.1 Refresh.** The tree walk runs every 2.0 s with the sampler, as before. CPU and memory are read every tick, and every 10 s while nobody sees the window ([system-metrics](system-metrics.md)). Command text and ports are read only for the one tab on the Processes page: `SysMetricsSampler::set_process_detail(Some(tab_id))`, called by `Sessions::set_process_detail`. `None` turns it off. Other tabs cause no call to `Probe::arguments` or `Probe::listen_ports` (test `detail_read_only_for_the_tab_on_the_page`). Setting the detail wakes the sampler at once. While the detail is on, each tick notifies the window, also when the telemetry panel is closed (test `detail_on_wakes_the_sampler_and_notifies_each_tick`). With the detail off, no code path reads the arguments or the ports (test `no_command_text_collected_while_closed`).

**3.1.2 What stops while the page is closed.**
- Command text and ports are not collected (#64, criterion 7).
- The tree walk keeps running, with the totals. The tracker keeps the (pid, start time) of each process it saw in a tree until the process ends (criterion 3).
- Dead keys (a pid with another start time, or an ended process) are removed first. Then the walk starts at the shell and at each detached process, so a process that a detached process starts later is kept (test `process_started_by_a_detached_process_is_found`). A pid that ended and was used again brings no tree into the tab, for a detached process or for the shell (tests `reused_pid_of_a_detached_process_brings_no_tree`, `reused_shell_pid_in_next_tick_brings_no_tree`).
- The shell is kept per tab as its pid and start time. A different pid in the tab's root replaces it (a new shell after "Start again"). The same pid with another start time is refused (test `new_shell_in_same_tab_is_accepted`).
- The tracker forgets a tab when the tab is no longer a root.

**3.1.3 Secrets.** The producer hides them before the text is stored (`mask_secrets`, `command_text`). Each argument is masked in turn, and a shell line inside an argument (for example `sh -c "..."`) is masked by its words, with quotes respected. The rules:
- A secret option (`--token`, `--password`, `-u`, `--user`) hides the whole next argument, quoted values with spaces included.
- A secret name hides its value: `NAME=VALUE`, `--name=VALUE`, and every `=` counts, so `--env=TOKEN=x` and `A=1;TOKEN=x` hide `x`. A name is secret when it holds a secret word (`token`, `password`, `passwd`, `secret`, `apikey`, `api-key`, `api_key`, `credential`, `auth`) or when its last part is `key`, `pwd` or `pat`.
- Headers: `Authorization:` and `Cookie:` hide the rest of the command, and a quoted header hides the rest of its word. Other secret headers (`X-Api-Key:`, `PRIVATE-TOKEN:`) hide the next word. JSON values under a secret key (`"password":"…"`) are hidden.
- Quoted words are masked by their own words, so `sh -c 'curl -H "X-Api-Key: …"'` hides the key. The depth is limited to 4 quoted levels; a quoted word deeper than that is hidden whole. A quote that never closes is an ordinary character. A quoted value after a secret name or option is hidden whole.
- Credentials in a URL: `scheme://user:password@host` becomes `scheme://user:••••••@host`, and a user part without a colon is hidden whole.
- A value that is a key by its form is hidden after `=` too (`X=ghp_…`, `--x=sk-…`), and curl's `-u` takes its value attached (`-uuser:…`).
- Values that are keys by their form: GitHub (`ghp_`, `gho_`, `ghs_`, `ghu_`, `github_pat_`), GitLab (`glpat-`), `sk-`, Slack (`xoxb-`, `xoxp-`), AWS access keys (`AKIA…`), and JWTs (`eyJ…` with two dots).

The mask is `••••••`. The method is best effort, and when unsure it hides more. It covers these forms, not every form of secret. The test `secret_forms_hidden_as_arguments_and_in_shell_lines` checks each form as separate arguments and inside `sh -c`, with invented values. The raw text never goes into `Debug` output, and the reads return no error text. Control characters become spaces, so a line break separates words. Invalid UTF-8 becomes U+FFFD, and the text is cut to 512 characters with an ellipsis.

**3.1.4 Detached processes.** A process that leaves the tree has parent 1, and macOS does not show its environment. So the tracker keeps each (pid, start time) it saw in a tab's tree. Its row has origin `Detached` until the process ends. The first refresh after the process ends removes it. A reused pid with a new start time is a new row, not the old one (test `reused_pid_with_new_start_time_is_a_new_row`).

**3.1.5 Commands run by rush.** Rush reports no command text. Its own process arguments show the command, so the sampler reads them, and this is the rule now (decided 2026-12-19; rush measured it):
- `rush-agent '<command>'` shows `<command>`. A `-c` or `--agent-prefix` after the name is dropped.
- `rush -c '<command>'` and `rush --agent-prefix '<command>'` show `<command>`.
- `rush <script>` shows the script by its file name, with the arguments after it. A script from stdin shows only `rush`, and the part that runs now is not known.
- An interactive rush (`rush`, `rush -l`, any flag) is not a rush command and is not marked.
- A command that rush starts as an external program, for example `/bin/sleep 8`, is an ordinary row with its own arguments.

A row for a rush command has origin `RushRun`. A rush command that left the tree keeps the origin `Detached`, so it stays in the background group. The place for a later report from rush (rush issue 93: pid, tab, start time) is `RushMark` (`pid` and `started_us`) in `ProcessRequest::marks`. Nothing fills it yet, and the wire format is not defined here.

**Arguments on macOS.** The arguments start at `4 + round_up(exec_end - 4, 8)`, where `exec_end` is the offset after the exec path's NUL. Only NUL bytes may lie between the exec path and the arguments; otherwise the buffer is refused (`None`). This was measured for four exec path lengths and for an empty argv[0] (test `real_child_with_empty_argv0_never_shows_environment`). The environment is never returned.

**3.1.6 The section.** (`src/process_page.rs`)
- An agent tab (Claude Code, Codex, agy) shows foldable sections `Overview`, `Processes`, and `Questions` (header ids `inspector-section-overview`, `inspector-section-processes`, `inspector-section-questions`) below the fixed status line. A shell tab has no `Processes` section, and has `Questions` only while there is a question, notice, or forwarded card. Folding is one window-wide setting saved in `Saved.inspector_sections`; a shell tab does not change the saved entry for `Processes`.
- The `Processes` section shows a summary of the listed rows (count, CPU, memory), the group "In this tab", the group "Left this tab (still running)" for detached processes, and a note that command text and ports are read while the section is open. A group without rows has no heading.
- Every process of the tab is a row, the shell and the agent included: the data does not say which one is the agent.
- The program (`argv[0]`, and the script of `rush <script>`) is shown by its file name, so that the arguments can be seen. A login shell (`-zsh`), a title that a process wrote over its name, and a whole shell line stay as they are.
- A row shows the command (one line, cut by width), a tag (listening ports, "run by rush", "detached"), and running time, CPU and memory. The running time is `mm:ss` below one hour, then `h min`, then `d h`. It is computed when the window draws, and each sampler tick draws it while the section is open; there is no timer of its own.
- Order: oldest process first, then pid. A new process is added at the end of its group, so a row moves only when a row above it ends or leaves the tab.
- Until the first read after the section opens, the rows that are known are shown with "Reading…" as their command. A process whose arguments cannot be read says "Command not available".
- The section is part of the scrolling column of the panel, so the header and status line stay fixed. All rows are built; there is no virtual list.
- The window asks for command text and ports (`Sessions::set_process_detail`) only while the `Processes` section of the selected agent tab is unfolded: Inspector open, window wide enough (or overlay open), `Processes` unfolded, and the window not closing. In every other case it asks for nothing.
- No action on a process: there is no button to stop one.
- Cost with 200 rows (release build, 2026-12-19): the words of the rows take 0.3 ms, the view 0.6 ms, and rebuilding and laying out the window when the section opens 3.6 ms. The rows are built again at each draw while the section is shown.

**Cost.** A release build, one tick with the detail on for a tab with 30 processes (31 rows with the shell), took 2.19 ms on average and 2.40 ms at worst over 50 ticks (test `measure_detail_tick_with_30_processes`, ignored, run with `--release -- --ignored`). This includes the host metrics of the same tick.

**Checked on macOS (2026-12-19).** A test program started a Python child that listened on a loopback port and was given `--token hunter2` and `url=https://u:pw@h/x`. The `KERN_PROCARGS2` read returned the arguments and not the environment. `proc_pidinfo` with `PROC_PIDLISTFDS`, then `proc_pidfdinfo` with `PROC_PIDFDSOCKETINFO`, returned the listening port and state LISTEN. The offsets are in `src/processes.rs` (`TCP_STATE_AT` and the others). The test `real_child_arguments_port_and_environment` runs the same check. Reading pid 1 gives no arguments and no error.

### 3.2 Pull request line (#65): contract

The lookup lives in the module `src/pull_request.rs`, and its design is in `docs/pull-request-lookup.md`. That document is the source of truth. This section lists only the types the window reads, as given when it was built:

```rust
// from src/pull_request.rs
pub struct PullRequest {
    pub number: u64,
    pub title: String,            // text from outside: one line, cut with an ellipsis
    pub review: ReviewState,
    pub checks: ChecksState,
    pub link: Option<String>,     // opens in the browser on click
}
pub enum ReviewState { Approved, ChangesRequested, ReviewRequired, None, Unknown }
pub enum ChecksState { Passing, Failing, Pending, None, Unknown }
pub enum Quiet { ToolMissing, SignedOut, Offline, Timeout, Unavailable }
pub enum Lookup { Found(PullRequest), None, Quiet(Quiet) }
pub enum Status { Ready(Lookup), Pending }
// Lookups::request(folder) -> Status. It never waits.
```

**What the window shows.**

| `Status` | Line in the Overview |
|---|---|
| `Ready(Found(pr))` | The line: number, title (one line, ellipsis), then the checks state and the review state in words. No counts: `ChecksState` has none. A click opens `link` |
| `Ready(None)` | Nothing. No line, no error (#65, criterion 3) |
| `Ready(Quiet(q))` | One quiet line, not an error color. The rest of the panel keeps working (#65, criterion 4) |
| `Pending` | The line of the same folder and branch stays while a refresh runs, and is replaced when the new answer arrives. Another folder or branch shows nothing until its own answer is in. Nothing above the section moves |

**Position.** The pull request section is the last part of the Overview, below Resources. Its heading is shown only when a line exists (`Found` or `Quiet`). `None` draws the empty state, and `Pending` keeps what is shown for the same folder and branch. So nothing above the section moves when a lookup finishes. The Auto-Ask pill of shell tabs stays after it in the panel code, but the approved artboard has no pill.

**Shown for agent tabs only.** The Overview of a shell tab has no pull request section. The section needs the program of the tab to be an agent (`Program` is not `Shell`), which an agent report sets. The artboard shows only agent tabs, so the rule of 1.2 is kept here. A shell tab asks `gh` for nothing: the lookup starts when an agent starts in the tab, and the call is counted in `tests/inspector_pull_request.rs`.

**Words.** Found: the number and the title in one line (cut by width), then the checks state and the review state, separated by a dot: `Checks passing · Approved`, `Checks failing · Changes requested`, `Checks running · Review required`, `No checks · No review`, and `Checks unknown` or `Review unknown` for an unknown state, which is never shown as passed. The icon is only a help for the words: check (passing), error (failing), sync (running), a dash (no checks), help (unknown). The artboard uses a progress icon for running and a radio icon for no checks; the symbols of the installed Material set are `Sync` and `Remove`. Quiet: one plain line, not an error color, in the words of `quiet_words`: "gh is not installed. Pull request status is unavailable.", "Not signed in to gh. Pull request status is unavailable.", "No connection to the host. Pull request status is unavailable.", "Pull request status timed out. It is asked again later.", "Pull request status is unavailable." (`glab` for GitLab).

**Link.** The line is a button only when the link is `https` on the host of the folder's remote, without user information (`safe_link`; the lookup checks it first). Another scheme or host gives no button, and the line is still shown. A click opens the link with `/usr/bin/open`, as the links of the terminal do.

**Lookup key and cache.** `Lookups::request` is keyed by repository and branch. The cache holds a result for 60 s. A request times out after 10 s. Rusterm sends at least 2 s between two requests (#65, criterion 5).

**Wake, not polling.** `Lookups` takes a callback that wakes the window when a pending request is done. The callback only sends a message to the window, and it never drops the `Lookups` (its drop waits for the callback). The window does not poll (#65, criterion 6: a slow request never blocks the window or the terminal). One `PullWorker` is made for the window (`src/pull_line.rs`). It asks `PullLines` on a thread of its own, because to ask reads the checkout of the folder, and wakes the window when there is another line ([why](pull-request-lookup.md#the-window-does-not-read-the-checkout-itself-298)). A timer thread sleeps until the earliest expiry of a cached answer, then the thread of the `PullWorker` asks again for the selected tab. The expiry counts from when the answer came in (`Look::stored_at`), not from the ask that found it cached, so an answer is never kept longer than 60 seconds. Nothing runs while the Inspector is hidden: the timer's wake finds no tab to ask for and does nothing. Closing the window drops the `PullLines`: the running `gh` is killed at once, and the window does not wait for it. When the disk holds that thread at this moment, the thread does it later.

**Refresh.**
- A change of folder or branch of the selected tab asks for the new key (criterion 2). The answer is kept with its folder and branch, and shown only for that key (`line_for`), so an answer that arrives after another tab was selected does not appear there.
- Selecting a tab asks the lookup, which answers from its cache (criterion 5). Many quick selections start one request, for the last tab (the other tabs share the minimum interval).
- A refresh of the same folder and branch keeps the shown line while it is pending, and replaces it when the new answer arrives (`replace_line`). So the section does not flicker every 60 seconds. A change of folder or branch shows nothing until its own answer is in.
- Lookups run only while the Inspector is open, the tab is selected, and its `Overview` section is unfolded. When the Inspector closes or `Overview` is folded, no new requests start.

**Auth.** Rusterm stores no token. It calls the user's own `gh` or `glab`, which use their own sign-in. Rusterm asks `glab` whether it knows a host, and does not read the `glab` config file. The field `Settings.glab_config` goes away in that branch (#65).

**Tests.** The tests use stub `gh` and `glab` programs on `PATH`, and make no network request (#65, criterion 7).

## 4. Start Claude and session naming (#75)

### 4.1 Name proposal, first match wins

| # | Rule | Example | Data source |
|---|---|---|---|
| 1 | The tab had a session name before: use it again | `rusterm:issue-74` (the tab was named this before) | `Session.session_name`, saved in `SavedTab.session_name` (`src/store.rs:133`) |
| 2 | The tab is in a linked worktree: `<workspace>:<worktree name>` | workspace `rusterm`, folder `../rusterm-wt/issue-74` gives `rusterm:issue-74` | Worktree detection in `src/git_head.rs` (it reads `gitdir:`). Worktree name = folder name (`src/discover.rs` creates `../<repo>-wt/<name>`) |
| 3 | The workspace has no `<workspace>:console` tab yet: `<workspace>:console` | workspace `weave`, no console tab gives `weave:console` | Names of all open tabs, in all workspaces |
| 4 | Otherwise: `<workspace>:<folder name>`. If the folder name equals the workspace name, use the branch name | workspace `checkout-platform`, folder `web-checkout` gives `checkout-platform:web-checkout`; folder `rusterm` in workspace `rusterm` on branch `feat/x` gives `rusterm:feat/x` | Folder name, then branch (decided) |

**Numbering.** If another open tab, in any workspace, already has the proposed name, a number is added (`-2`, then `-3`, and so on; the comparison ignores upper and lower case). The tab's own name does not count. The numbered design is artboard `Shell/Start-claude-numbered`, with a note that names the other tab.

**Details.**
- The name "of another tab" is its session name (`Session.session_name`).
- The name a tab had before (rule 1) is kept in `Session.former_name` when Claude Code reports a name, and saved as `SavedTab.former_name` when the tab no longer has that name.
- A linked worktree is a folder whose `.git` is a file that points into `.git/worktrees/`. A submodule is not one. The worktree name is the name of that folder.
- Rule 4 without a folder name uses the branch; without both, the name is the workspace name alone.
- Characters that the name may not hold (section 4.2) are removed from a proposal, and it is cut to the length limit.

**Edit.** The user can change the name before the start. A changed name is the name that is used (criterion 3). An empty name, or one of spaces only, starts Claude without `--name` (criterion 3). The changed name belongs to its tab and is not saved. The field does not take focus by itself.

**Out of scope.** Names for Codex and agy. Renaming a session that is already running.

### 4.2 Safe passing to the shell

The name is typed into the tab's PTY as one line. Quoting protects against the shell, and the rules below protect against everything else.

1. **Refuse control characters.** All of C0, DEL, C1, the line and paragraph separators (U+2028, U+2029) and the characters that change the direction of text are refused. The field drops them, also from pasted text. The line is checked again right before it is written, by the process that writes it. **Length limit: 128 bytes of UTF-8.**
2. **Quote in single quotes.** Inside single quotes the shell does not expand `$`, backticks, `;`, `|`, `&`, `!` or spaces. A single quote inside the name is written as `'\''`.
3. **Use `--name=` with the value attached.** A name that starts with `-` must not be read as an option. `--name=-n` gives the value `-n`.
4. **Send one line.** The line and one Enter are written to the PTY in one write. A failed request to `rustermd` is not sent again, because it may have arrived.

| Name typed | Line sent to the shell |
|---|---|
| `rusterm:issue-74` | `claude --name='rusterm:issue-74'` |
| `it's $HOME` | `claude --name='it'\''s $HOME'` |
| `a; rm -rf x` | `claude --name='a; rm -rf x'` |
| `` `id` `` | `claude --name='`id`'` |
| `-n` | `claude --name='-n'` |
| empty | `claude` |

Checked with a stub `claude` in `/bin/sh`, zsh, bash and rush (`tests/start_claude_shells.rs`): each name of the table arrives as one argument and nothing else runs. The installed `claude` (2.1.353) lists `-n, --name <name>` in its help and accepts `--name=-n --version`; no session was started.

### 4.3 When the button can be used

The button is there for a shell tab. It is enabled only when it is certain that the tab shows its prompt, no program runs in the foreground and nothing is typed. When that is not certain it is disabled, and its accessible name says why.

The process that holds the PTY decides (the window for its own shells, `rustermd` for a tab of the daemon), in `Terminal::prompt` (`src/terminal/prompt.rs`). All of these must hold:

1. The shell marked the end of its prompt (OSC 133 `B`). Marks `A`, `C`, `D` and a reset take it back.
2. Nothing was written to the terminal since that mark: keys, pasted text, history arrows, control input, auto-Ask.
3. The mark counts only if the last input before it ended a line: it ended with Enter (not Alt+Enter) or was Ctrl+C. Text typed while a command ran keeps the button off until Enter.
4. The shell itself is in the foreground, the tty is not in line or echo mode, bracketed paste is on and the alternate screen is off.
5. The cursor line is as it was at the mark, and nothing follows the cursor. A resize does not change this.
6. 200 ms have passed since the mark, so that input that waited for the shell has started.

The click does not trust the drawn button. The holder of the PTY checks all of this again and writes the line in one step, with its input locked.

| State | Accessible name |
|---|---|
| Ready | `Start Claude` |
| No mark seen (zsh or bash without shell integration, or a shell that marks only OSC 133 `A`) | `Start Claude unavailable: this shell does not mark the end of its prompt` |
| A program in the foreground, or not at the prompt | `Start Claude unavailable: a program is running in this tab` |
| Something typed | `Start Claude unavailable: something is typed at the prompt; press Enter or Ctrl+C` |
| Not yet settled or not certain | `Start Claude unavailable: the prompt is not ready` |
| Shell ended | `Start Claude unavailable: the shell has ended` |
| `rustermd` of an older version | `Start Claude unavailable: the background session is from an older Rusterm` |

Limits: a program that the shell runs inside itself (a built-in `read`) and prints a forged mark while it also turns on raw mode and bracketed paste is not told apart. Deleting typed text with Backspace does not enable the button again; Enter or Ctrl+C does. A shell that draws text to the right of the cursor at an empty prompt, such as a right prompt, keeps the button off.

After the start, keyboard focus is in the terminal, and the panel shows the agent content when the report arrives. When `claude` is not installed, the shell shows its own error.

### 4.4 Resume a recent session

The panel lists up to 3 Claude Code sessions of the tab's folder, newest first, from `~/.claude/projects/<folder>/*.jsonl`. A background thread reads at most 2000 entries of that directory, opens at most 10 files, and reads at most 64 KiB from the start and 64 KiB from the end of each. A session whose transcript names another folder is left out. The line shows the session's title (its custom name, agent name or generated title, else its branch, else the start of its id) and its age. Without a session there is no heading.

A session that another open tab holds (its `claude_session_id`, in any workspace, also a tab that waits to resume it) is not listed, so that it is not opened twice. It is left out before the limit of 3, so older sessions move up, and it is listed again when that tab no longer has it. The click checks this again and types nothing when another tab has the session by then.

Limits: only the tabs of this window are known. A Claude Code session outside Rusterm is not detected, nor is one in a tab that was closed and can still be brought back. A session that just started is known only when its tab reports it.

**Resume** types `claude --resume <id>` under the same rules as Start Claude (4.3). The id must pass `claude_session::is_valid_session_id` and must not start with `-`.

## 5. What is saved over a restart (#63 criterion 5, #74)

### 5.1 Today

The file is `~/Library/Application Support/rusterm/workspaces.json` (README). `src/store.rs` writes it on a background thread, atomically. The version is `VERSION = 2` (`src/store.rs:20`). The saved types are:

- `Saved` (`src/store.rs:105`): selected workspace, workspaces, font size, sort order, global feature flags.
- `SavedWorkspace` (`src/store.rs:117`): name, folder, tabs, sort, pins.
- `SavedTab` (`src/store.rs:133`): `tab_id`, folder, pinned, `claude_session_id`, `session_name`, `last_status`, `task_summary`, feature overrides.

### 5.2 Other saved fields

- **Inspector open or closed** (#63, criterion 5). **Implemented** in `Saved.inspector_open` (`src/store.rs`, `src/lib.rs`) with `#[serde(default, skip_serializing_if = ...)]`. This follows the pattern of `workspace_sort`. Because the field is optional, the file version does not need to change.
- **Session name** is already saved (`SavedTab.session_name`). The name typed in the field before the start is not saved (decided).
- **Section folding and order** (#539, decided 2027-01-01). **Implemented** in `Saved.inspector_sections` as an optional ordered list of `{ "id": "<id>", "open": <bool> }` with no change to the file version. Default (first start or missing field): `Overview` unfolded, `Processes`, `Questions`, and `Messages` folded. Unknown ids are preserved and not shown; missing built-in sections are added at their usual place (with `messages` appended last so older 3-section files keep their order and folding); duplicate ids keep the first entry; an unreadable value falls back to the first-start state without losing the rest of the file. Pinning a waiting question and folding while a question waits are transient and are never saved.

### 5.3 The two start paths and the shared functions that apply saved values (#74)

Every start goes through `window()`, which builds the window in one of two ways:

1. **No live sessions in the daemon.** `Rusterm::restored` builds the window from the saved file.
2. **Live sessions in the daemon.** `Rusterm::reattach_from_daemon` builds the window from the daemon layout that `rustermd` holds. The saved file is read in this path to find tab ids that the layout lacks.

Both entry points, `live_app_auto_daemon` (the normal GUI path, attached to `rustermd`) and `live_app_with_notifier` (used by `--smoke`, without a daemon), reach `window()`.

The saved values are applied by three shared functions, `apply_saved_tab_settings`, `apply_saved_workspace_settings` and `apply_saved_app_settings`. Both paths call them, so the values are applied the same way on either path. Tabs are matched by `tab_id`. A layout without tab ids (a daemon from before 0.4.0) is matched by workspace, position and folder. Values that live sessions report (`task_summary`, `last_status`, `claude_session_id`) are not overwritten by an older saved value.

The reason for this structure is a bug in the re-attach path, which did not apply the pins, session names, Auto-Ask overrides, sort orders, font size or global Auto-Ask setting, and then wrote the file back without them (#74). The fix is in PR #77, which probably merges first or soon after. Its tests are the acceptance criteria of #74 (1 to 7). `inspector_open` (section 5.2) is applied by the same functions, so it works on both paths.

## 6. Keys, focus and accessibility

### 6.1 Keys

| Key or action | Effect |
|---|---|
| `⌘I` | Opens or closes the Inspector (#63) |
| Context row button | Same as `⌘I`. Design id `inspector-toggle-btn`, label "Toggle Inspector" |
| Tab | Moves focus through the panel's controls in order: section headers, unfolded section content, buttons |
| Enter / Space on a section header | Folds or unfolds that section (disclosure state reported via `disclosure_expanded`) |
| Enter on "Start Claude" | Starts Claude (section 4) |
| Close button | Closes the panel. Design id `inspector-close-btn`, label "Close Inspector" |

Existing shortcuts are not changed. In wide docked mode when focus is in the terminal (outside `Questions` and narrow overlay mode), `Esc` is not used by the Inspector, because `Esc` belongs to the running program. For `Questions`, the narrow overlay, active confirmations, text editing, and IME composition, see section 6.2 below (priority: IME → confirmation → text edit → close overlay or return focus to the terminal).

### 6.2 Focus

- In **wide docked** mode, opening or closing the Inspector resizes the terminal and its PTY. In **narrow overlay** mode (`< 60` columns, `#501`), opening or closing the temporary right-side overlay leaves the terminal width and PTY unchanged, and `Esc` inside the overlay follows IME → confirmation → text edit → close overlay. Keyboard focus returns to the terminal (#63, criterion 4). Today the terminal already restores focus to `terminal-screen` (README).
- Focus is not moved into the Inspector when it opens, so typing still goes to the terminal. The session name field does not look focused unless it has keyboard focus. The artboards show it unfocused.

### 6.3 Ids

Design ids from the canvas, and the ids used in code today:

| Element | Design id (canvas) | Code today | Planned |
|---|---|---|---|
| Panel | `inspector-pane` | none | `inspector-pane` |
| Overview header | `tab-overview` | `inspector-section-overview` | keep |
| Processes header | none | `inspector-section-processes` | keep |
| Questions header | none | `inspector-section-questions` | keep |
| Messages header | none | `inspector-section-messages` | keep |
| Messages waiting count pill | none | `inspector-section-messages-badge` | keep |
| Messages body | none | `inspector-messages` | keep |
| Messages direction switch | none | `inspector-messages-direction` (`inspector-messages-dir-received`, `inspector-messages-dir-sent`) | keep |
| Messages show all button | none | `inspector-messages-show-all` | keep |
| Start button | `inspector-start-claude` | `inspector-start-claude` | keep |
| Resume button | none | `inspector-resume-0` to `-2` | keep |
| Session name field | `inspector-session-name` | `inspector-session-name` | keep |
| Pull request line | none | none | `inspector-pr-line` |
| Processes list | none | `inspector-processes` | keep |
| Branch chip | none (the approved design has no id) | `info-branch` (`src/view.rs`, `context_row`) | keep |
| Agent label | none | `info-agent` | keep |
| OSC 7501 state | none | `osc7501-kind`, `osc7501-progress`, `osc7501-subtasks` (`src/view.rs:1863`, `1895`, `1917`) | keep |

The design ids and the code ids do not have to match. The Rust side uses the Surface node ids. The table only fixes the names to use.

### 6.4 Accessibility

- Icon-only buttons have an `aria-label` (toggle, close, copy).
- The status line is a polite live region: a state change is announced once.
- The "missing tool" line is text, not an icon only.
- Text contrast follows the rule in `README.md` for the terminal colors: 4.5:1 for text.

## 7. Acceptance criteria and planned tests

Each test is written before the code, as `AGENTS.md` asks. The tests of #63 exist, under other names, in `tests/inspector_ui.rs`, `tests/inspector_git.rs`, `tests/daemon_reattach.rs` and `src/inspector_tests.rs`. The other tests are **planned**.

| Issue | Criterion | Planned test | Level |
|---|---|---|---|
| #63 | 1. Selecting another tab or workspace changes the Inspector | `inspector_follows_selected_tab` | unit (lib state) |
| #63 | 2. OSC 7501 updates the status; no report, no invented state | `no_report_shows_no_state` and `osc7501_updates_status` | unit |
| #63 | 3. Time restarts only when the state changes | `status_since_changes_only_on_status_change` | unit |
| #63 | 4. Open and close resizes the PTY and returns focus to the terminal | `toggle_resizes_pty_and_returns_focus` | integration (live app) |
| #63 | 5. Open state is kept after restart | `inspector_open_survives_restart_both_paths` (through the shared function of section 5.3) | integration (store, both entry points) |
| #63 | 6. At 1280 px with a long path, branch and title, no text leaves the panel | `inspector_layout_1280_long_text` | UI layout check |
| #63 | 7. Below the minimum width the panel is hidden | `inspector_hidden_below_60_columns`: hidden when the terminal would get fewer than 60 columns; visible at 1280 px with the default font | unit (column arithmetic) |
| #63 | 8. Shell shows shell content; changes to agent content when an agent starts | `shell_content_then_agent_content` | unit |
| #64 | 1. Command started by an agent through rush appears only in its tab | `process_list_scoped_to_tab_id` | unit (fixture tree) |
| #64 | 2. Rush command shows its text, from its arguments (rush reports none) | `rush_run_command_text_from_arguments`, `rush_run_row_is_marked_and_interactive_rush_is_not` | unit (fixture arguments) |
| #64 | 3. Detached process stays under its tab in the background group until it ends | `detached_process_remembered_until_exit` | unit (fixture tree) |
| #64 | 4. A listening TCP port is shown | `listening_port_shown` | unit (fixture socket) |
| #64 | 5. Token or password is hidden | `secrets_masked_in_args_and_env` | unit |
| #64 | 6. Ended process leaves the list at the next refresh | `ended_process_removed_at_next_refresh`: identified by pid and start time, so a reused pid is not confused with the old process | unit |
| #64 | 7. While the page is closed, no command text or ports are collected | `no_command_text_collected_while_closed` | unit (counter on the collector) |
| #65 | 1. GitHub and GitLab remotes recognized in SSH and HTTPS form; self-hosted GitLab | `remote_parse_github_gitlab_selfhosted` | unit |
| #65 | 2. Branch change changes the line | `branch_change_starts_new_lookup` | unit (stub `git`) |
| #65 | 3. No PR, no remote, unknown host: no line and no error | `no_pr_no_remote_unknown_host_no_line` | unit |
| #65 | 4. Missing, signed out or offline: one quiet line; rest works | `quiet_variants_one_line` (`ToolMissing`, `SignedOut`, `Offline`, `Timeout`, `Unavailable`) | unit with stub `gh`, `glab` |
| #65 | 5. Quick tab selections do not start a request each; cache is used (60 s); at least 2 s between requests | `quick_selection_uses_cache_and_spacing` | unit with stub tool that counts calls |
| #65 | 6. A slow request never blocks the window | `slow_lookup_does_not_block_window` | unit with stub that sleeps |
| #65 | 7. Tests use stub `gh` and `glab`; no network | `stub_tools_only_no_network` | unit (environment check) |
| #75 | 1. Each naming rule gives its name; first match wins | `name_rules_first_match_wins` (one case per rule) | unit |
| #75 | 2. A used name gets a number; check covers all workspaces | `name_collision_numbered_across_workspaces` | unit |
| #75 | 3. A changed name is used; empty name starts Claude without `--name` | `edited_name_used_empty_name_no_flag` | unit |
| #75 | 4. Spaces, quotes, `$`, backticks, `;`, line break: one argument; leading `-` is a value | `name_quoting_one_argument` with `sh -c` and stub `claude` | integration (shell) |
| #75 | 5. Button only at a prompt with nothing typed; does nothing otherwise | `start_button_only_at_empty_prompt` | unit |
| #75 | 6. After start: agent content; focus in terminal | `start_switches_content_and_focus` | integration |
| #75 | 7. `claude` missing: shell shows its own error; tab stays usable | `missing_claude_shows_shell_error` | integration (stub PATH) |
| #245 | 1. A step that fails or is too slow gives an error | `a_step_that_fails_is_an_error_and_not_a_count`, `a_step_that_says_too_much_is_an_error_and_not_a_part_of_the_count`, `a_step_that_is_too_slow_is_an_error_and_not_a_count`, `new_files_are_not_counted_after_the_time_limit` | unit (stand-in for `git`) |
| #245 | 2. A failed count leaves the line as it was; the next good one replaces it | `a_failed_count_keeps_the_last_good_one_until_the_next`, `a_repository_that_git_cannot_read_keeps_its_count` | unit (worker, damaged index or configuration) |
| #245 | 3. No repository, no line | `a_folder_that_is_no_repository_any_more_loses_its_count`, `the_changes_line_counts_a_repository_and_is_absent_elsewhere` | unit, integration |
| #245 | 4. A repository without a commit counts its new files | `a_repository_without_a_commit_counts_its_new_files`, `a_branch_that_cannot_be_read_is_not_a_repository_without_a_commit` | unit |
| #245 | A kept count does not outlive its folder | `a_failed_count_shows_no_number_of_another_folder`, `a_folder_that_was_made_again_does_not_keep_the_old_count` | unit (worker) |
| #449 | A renamed file is one file; new files count their lines for every name | `a_renamed_file_is_one_file`, `a_renamed_and_changed_file_is_one_file_with_its_own_lines`, `the_lines_of_a_new_file_count_for_every_name`, `a_tracked_file_with_an_unusual_name_counts_its_lines` | unit |
| #449 | Three starts of git, and "no repository" is still certain | `a_count_starts_git_three_times`, `a_working_tree_that_is_elsewhere_is_no_repository`, `a_working_tree_that_the_configuration_names_is_counted`, `a_folder_without_a_working_tree_is_no_repository`, `a_step_that_finds_no_repository_inside_one_is_a_failure` | unit |
| #449 | No count while nobody can see the line | `a_folder_is_counted_only_while_its_line_can_be_seen`, `nothing_is_counted_without_a_folder`, `nothing_is_counted_while_nobody_sees_the_window` | unit |

## 8. Out of scope

- Profiles and the sign-in method (shipped in merged PR #66; left out of this original spec).
- Reading agent transcripts.
- Model and context usage of agy. The rows MODEL, CONTEXT and COST of Claude Code are described in [context-usage.md](context-usage.md) (#209).
- Full diff, the conversation, host-wide CPU or rush statistics.
- Stopping a process from the Inspector (#64).
- Creating, merging or commenting on a pull request (#65).

## 9. Decisions and open questions

### 9.1 Decided (2026-12-19), written into the sections above

- **No report**: no status line and no invented state. The panel shows the shell content. A process that ended is shown by the terminal area, as today (1.3).
- **Label**: `Waiting for sign-in` (1.3).
- **No Session tab**. The pages are Overview and Processes. While only Overview exists (#63 before #64), there is no tab row (1.1, 6).
- **Minimum width**: the panel hides when the terminal would get fewer than 60 columns at the current font size. No fixed window width is used. At 1280 px with the default font the panel is visible (1.3, 7).
- **Panel hidden**: the tab icon shows the status as today, and nothing more (1.3).
- **Rule 4**: the folder name. If it equals the workspace name, the branch name (4.1).
- **Numbers**: `-2`, `-3`. The comparison ignores upper and lower case (4.1).
- **rush emits OSC 133 `A`**, confirmed in its source (4.3). The button is disabled when it is not certain that the prompt is empty.
- **rush must report the commands**. The console session asks `rush:console` when #64 starts (3.1.5).
- **#57 is done**. `RUSTERM_TAB_ID` is the key for tabs (2).
- **#74 is read**. The two start paths and the one place that applies saved values are in 5.3.
- **Removal of a process**: at the first refresh after it ended, identified by pid and start time (3.1, 7).
- **Status line**: a polite live region (6.4).
- **Running, done and idle**: shown by the status line artboard `Main-status-line` (1.3).
- **Secrets**: credentials in URLs, and the values of `Authorization` and `Bearer`, are hidden too. Best effort (3.1.3).
- **Process walk**: command text and ports are read only while the page is open. The tree walk may keep running (3.1.2).
- **Settings**: `Settings.glab_config` goes away. Rusterm asks `glab` whether it knows a host (3.2).
- **Pull request contract**: the types of the module `src/pull_request.rs`. Cache 60 s, timeout 10 s, at least 2 s between requests, a wake callback, no polling (3.2).
- **Profiles and sign-in**: out of this original spec; shipped in merged PR #66 (8).

### 9.2 Still open

1. **Length limit for a session name**: 128 bytes (4.2, #75).
2. **How to tell that text is typed at the prompt**: 4.3 (#75).
3. **`claude --name=VALUE` and the quoting**: checked in #75 (4.2).
4. **Pull request types** (3.2). If the types of `src/pull_request.rs` change, section 3.2 changes too.
5. **macOS calls for arguments and listening ports** (3.1). Verified on 2026-12-19 with a real child process (3.1, last paragraph).
6. **Panel hiding width** (1.3). Settled in #63: 1116 px at the default 13 px font.
7. **Pull request line: visual check** (3.2). Checked on 2026-12-19 with images of the real window, rendered offscreen with invented data and a stub `gh`: checks passing, failing, running, no checks, and the longest quiet line at 1280x800, and passing scrolled to the end at 1120x400. They match the cards 1 to 5 of `Main-pr-line` in words and colors. Differences: the Auto-Ask pill stays under the section (the artboard has none, and the pill stays last); the quiet line wraps to two lines at 264 px, where the artboard has one; the Inspector is hidden at 900 px (1.3), so the section is not visible there; the sync and remove icons are the stand-ins of 3.2. The header and the status line of the window differ from the artboard, because the window was rendered with other data; they are not part of the section.

## 10. Design artboards

Canvas: "Rusterm Design", https://claude.ai/artifact/1hWafRMdBVZFFcFcoskNNy. The existing artboards are not changed.

> **Historical reference.** The Claude Design links below are kept as historical records for the previously approved artboards listed here (not all screens have moved to Folio). For the revised `#501` question-answering layout, follow the Folio `Rusterm Design` master design listed at the top of this document (`design-rusterm-ask-inspector-501` `v1`).

Existing artboards used by this document:

- Overview of the approved panel: https://claude.ai/artifact/1hWafRMdBVZFFcFcoskNNy#artboard-Main-inspector (port of Stitch screen `08027c0193664472bbdcceb4a710eb7c`)
- Failed agent: https://claude.ai/artifact/1hWafRMdBVZFFcFcoskNNy#artboard-Shell-Failed-agent
- Failed agent in the main window, on Archive since 2026-12-22 (#191): https://claude.ai/artifact/1hWafRMdBVZFFcFcoskNNy#artboard-Main-agents-failed
- Shell fallback notice: https://claude.ai/artifact/1hWafRMdBVZFFcFcoskNNy#artboard-Shell-Shell-fallback
- Shell failed to start: https://claude.ai/artifact/1hWafRMdBVZFFcFcoskNNy#artboard-Shell-Shell-failed
- Shell exited: https://claude.ai/artifact/1hWafRMdBVZFFcFcoskNNy#artboard-Shell-Shell-exited

New artboards, **approved by the owner on 2026-12-19** (added to the canvas in this PR; existing artboards are unchanged). The panel position rule of the note at the top applies: the top edge of the panel is at the level of the context row, as in `Main-inspector`.

- Shell content with Start Claude and an editable session name: https://claude.ai/artifact/1hWafRMdBVZFFcFcoskNNy#artboard-Shell-Start-claude
- The same with a name that got a number: https://claude.ai/artifact/1hWafRMdBVZFFcFcoskNNy#artboard-Shell-Start-claude-numbered
- Processes page: https://claude.ai/artifact/1hWafRMdBVZFFcFcoskNNy#artboard-Main-processes
- Pull request section in the Overview, last, at 320 px, in six states (checks passing, failing, running, no checks, quiet line, and the pending or no-PR empty state): https://claude.ai/artifact/1hWafRMdBVZFFcFcoskNNy#artboard-Main-pr-line
- Narrow window with the panel hidden and the Inspector button shown as not available (pre-`#501` historical artboard; see Folio `design-rusterm-ask-inspector-501` `v1` for the narrow overlay): https://claude.ai/artifact/1hWafRMdBVZFFcFcoskNNy#artboard-Main-narrow
- Status line in all states at 320 px (waiting for permission, reply and sign-in; running; done; failed; idle; no report): https://claude.ai/artifact/1hWafRMdBVZFFcFcoskNNy#artboard-Main-status-line
