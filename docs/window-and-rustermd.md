# The window never waits for rustermd

Design for #174. It is written before the code; each part below says which pull request brings it. The first one has the screens and the input queue: a paste, a button or a resume is only safe on a late screen when a worker looks again right before it types, and that worker is the queue. The part about GPU buffers is chrischeng-c4/surface#583 and not in here.

## The problem

One thread draws the window and takes the keys, the pointer and the control commands. Without this change this thread also asks `rustermd`, and waits for each answer:

- `Live::refresh` fetches the whole screen as JSON and parses it.
- Each key is two requests, `acknowledge_status` and `write_user`.
- Each wake of a tab asks for its state twice, and `tab list` asks twice for each tab.
- `tab open` runs git and starts the shell.

All of them share one connection, locked from the question to the answer. So the window stops for as long as `rustermd` is late: 0.5 to 4.2 s was measured on a busy Mac, and up to 10 s, twice, is possible, because a read gives up after 10 s and is tried once more.

## The rule

**After the first frame, the thread of the window makes no request to `rustermd` and runs no git.** It reads what it knows, leaves work in a queue, and hears of the result by a wake.

A build with debug assertions counts the requests that this thread makes, and the tests require that the count stays 0. What happens before the first frame may wait: there is nothing yet that could stall. The subscription does not wait there either, because it is the one question that `rustermd` can leave open while it answers all others ([below](#the-first-answer-to-the-subscription-322)).

## Threads and connections

| Thread | How many | What it does |
|---|---|---|
| Window | 1 | Draws, takes input, reads the mirror of a tab, puts work in queues |
| Subscription (`rustermd-sub`, exists today) | 1 | Subscribes, at the start and after a break, hears the wakes of `rustermd` and marks the tab as changed |
| Screen reader | 2 | Fetches the state and the screen of changed tabs that are shown |
| State reader | 1 | Fetches the state, without the screen, of changed tabs that are hidden |
| Tab writer (`tab-input`) | 1 for each tab with work, ends 2 s after its queue is empty | Sends the queue of one tab in order |
| Layout, Auto-Ask switches | 1 each while there is something to send | Sends the newest value; values in between are skipped |
| Control worker | 1 for each command that has to wait | `tab read`, `tab send`, `tab open` and so on |
| `awake` | 1 | Tells macOS while there is work, so that a hidden window is not held back ([app-nap](app-nap.md)) |

Two screen readers, so that the tab the user switches to is fetched also while the answer for the tab before is late. A tab has at most one fetch on its way.

**Who owns a connection.** `DaemonClient` keeps a small pool. A request takes an idle connection or opens one, uses it alone, and puts it back after a complete answer. So two threads never wait for each other's answer. After an error or a timeout a connection is closed and never used again: a late answer on it could be taken for the answer to the next question. At most four idle connections are kept. An idle tab costs no thread and no connection. At most 24 writers have a request on its way at the same time; the others wait for their turn. One pair of threads and connections for each tab was rejected: a window with 137 tabs would need more files than the 256 that macOS gives an app ([open-files](open-files.md)).

`rustermd` serves each connection on a thread of its own and does not change. The fix works with a `rustermd` that already runs, so no tab has to stop for it. The protocol stays as it is.

## Screens (part 1, first pull request)

`WindowTransport` is the `SessionTransport` of a tab in the window. It holds the **mirror** of the tab: the newest screen, the exit, the reported status, the folder, the branch and the process id. `snapshot()` and `program_status()` return the mirror at once.

1. `rustermd` says that a tab changed. The subscription marks the tab.
2. A reader clears the mark, fetches, puts the result in the mirror and wakes the window.
3. A mark that is set while the fetch is on its way starts another fetch after it.

The mark is one flag, so there is no queue of screens. Screens in between are skipped. The last one is not: the flag is cleared before the question is asked, so a later change always sets it again. A fetch that fails sets the mark again and pauses first, whatever the error was; only an answer that is itself an error, as for a closed tab, does not. When `rustermd` is gone, the fetch stops, the last screen stays, and the window keeps the Claude ids of its tabs, as today.

Resizing, scrolling and clearing do not make `rustermd` send a wake. The thread that sent such a request marks the tab after the answer.

A hidden tab gets no screens. When it is shown, the window draws its last known screen at once, and the current one replaces it when it arrives. Normally that is the next frame or the one after. The screen of each tab is read once also while it is hidden, so that a tab that was never shown has one. A screen counts as current only when it was asked for after the tab was shown and nothing changed since.

Each build of the view says for every tab whether it is shown. A tab for which that is the same as before asks nobody: it takes no lock of the readers and wakes none of them, so the window does not wait for a reader that holds the lock and has lost the CPU (#297). A tab that is shown or hidden takes the lock once, and wakes the readers after it only when it has something to read. What was said last is kept with the tab in the window (`Live`). It lives as long as the entry of the tab at the readers, which a broken subscription does not change; a tab that is attached again gets a new entry and says it again.

The subscription can break while `rustermd` runs: it drops a subscriber that does not read for 2 s, for example on a Mac that slept. The window then subscribes again and marks all tabs. It takes `rustermd` for ended only when it said so, when it cannot be reached, or when another process answers at its socket.

### The first answer to the subscription (#322)

`rustermd` answers a subscription with "ok" and then sends news when there is some, which can be hours later. So the wait for news has no limit, but the wait for the "ok" needs one. It had none: with a `rustermd` that took the connection and did not answer, the window stayed without a picture for ever, or got no news any more after a break.

- **The limit is 10 s for the whole "ok"**, as for other answers. It is not a limit for each read, because an answer that comes in pieces would start it again with each piece.
- **After the "ok" there is no limit.** The limit belongs to the socket and not to one copy of it, so taking it off once is enough for all of them. News that arrive together with the "ok" stay in the buffer and are heard first. macOS refuses to change the limit of a socket whose other end is gone; that is no error here, because what has arrived can still be read, and after that the end is seen at once.

**The window does not wait for it at the start.** A limit alone would still be 10 s without a picture. So `Listener::start` returns at once, and the thread `rustermd-sub` subscribes, in the same way as after a break: greet, compare the process with the one that the window greeted first, subscribe, mark all tabs. The marks are needed because tabs may have changed before the subscription was there.

Until then the tabs are there and take input. Each one shows the screen that was read when it was attached. New output by itself shows when the subscription is there; a resize or a scroll reads the screen before that too. This is what a subscription that broke looks like too, and nothing new is shown to the user.

When the subscription fails, the window tries again after 1 s, for as long as it is open, and writes one line to the log for the first of these failures. Before this change an error at the start made the window go on without `rustermd`, with shells of its own, although one ran and had the tabs. Only the guard before a resume then kept their Claude conversations from being resumed a second time.

**A subscription that ends right after its "ok"** is not opened again at once: from one "ok" to the next try it takes at least 1 s. Without this pause a `rustermd` that ends each subscription would keep the thread busy without rest.

### A `rustermd` that greets and then does not answer (#322)

The window asks for the status before it opens, with the list of the running tabs. **No answer does not mean that there are no tabs.** A window that took it for that would start all saved tabs beside those that run, and store a layout without them. So the status belongs to the question whether there is a `rustermd` (`live_app_after_move`), and an error in it leads to the same places as one in the greeting:

| After the greeting | What the window shows |
|---|---|
| It does not answer within 10 s, or answers something else, and still listens | "Rusterm cannot reach rustermd", with "Try again". Nothing is started or stopped. |
| A stop of it has begun | "Your tabs are still ending". The window waits, as when it is opened during a stop. |
| Nothing listens any more | A window with shells of its own, as without a `rustermd` |

The process id of the subscription comes from this answer too, so the window never takes the news of another `rustermd` for those of its own tabs.

**Limit:** a stop that begins after the status, while the window is being set up, is seen too late. Its tabs then say "Try again", and that works only after Rusterm was opened again.

**How long the first picture can take.** Normally these questions take a few milliseconds. In the worst case, when each answer comes just within its limit:

| Step | At most |
|---|---|
| Wait for a stop that has begun | 1.3 s |
| Greeting, a pause of 0.5 s, and a second greeting | 20.5 s, and up to 10 s more when a `rustermd` has to be started |
| Status, asked once | 10 s |
| Sum | about 32 s, or 42 s with a start |

A `rustermd` that does not answer at all gives the message after about 21 s, and one that freezes after the greeting after 10 s. One that freezes after the status does not hold the picture back: the window has its tabs at once. The subscription is not in this sum any more, and neither is the first layout (see [the first layout](#the-first-layout-352)). A picture before the answers is #352.

### The first layout (#352)

The window used to send its layout once before its first frame, and to wait for the answer, up to 20 s. Then the thread for the layout sent the same layout again. Now only the thread sends it, with the first build of the view.

- Nothing in the window reads this answer. What the window shows comes from the status that it already has.
- **A `rustermd` that has no layout yet** (it has just started, or its tabs were opened by the CLI) goes on without one until the request arrives. That is the state that it had before the window was opened. A second window that asks in this time takes the workspaces from `workspaces.json`, as every first window does, and a `hive` command that comes neither from a tab nor with a profile counts for the Default profile.
- **A `rustermd` that has a layout** keeps the one of the last window for that time. The new window has read the same one.
- A layout whose connection ends is sent again by the thread, and a quit waits for it as for each later one.
- The status still comes first. A window that has no status has no layout either, so it stores none (#322).

### What a screen that is late does

| What | Behaviour |
|---|---|
| Selection | Its positions count from the oldest line, not from the top of the view, so a late screen does not move it. A new size and Clear drop the selection and the gesture at once, and again when their screen arrives: the lines are at other places by then, and ⌘C would copy other text. |
| Drag over the edge | The view scrolls later. When the new screen arrives, the selection is extended to the last place of the pointer, without scrolling again. |
| Copy | The text is asked for in the background, and the clipboard is set when it arrives. The copies of all tabs are numbered, and an older one that arrives later does not replace a newer one. The copy buttons (`! <cmd>`, a failed link, the resume notice, Hive) are numbered too. A copy in a text field of the window or in another app is not known here, so a late ⌘C can still replace it. |
| Paste after a copy that is late | The paste first asks whether a copy is late, and only then reads the clipboard. It types the text of that copy, in whatever tab it was pressed, also when that tab is hidden by then. What is typed after it waits behind it. When the copy fails, nothing is typed: the clipboard still has an older text. A copy of nothing leaves the clipboard as it is, and that is typed. |
| Paste, `tab send` | The writer reads the screen and the status right before it types, so the paste marks fit the program as it is then. |
| Word, line and link under the pointer | Read from the shown screen, which also holds the rows of a wrapped line outside the view. |
| Mouse reports | Encoded with the mode and the cell of the screen that the user sees. In a tab that was just shown a press, the wheel and a move of the pointer do nothing until its current screen is there: the program that wanted them may have ended, and they would be typed at the prompt. The lines of the wheel do not add up in this time. |
| A key after scrolling | The view goes back to the bottom also when the scrolled screen has not arrived yet. |
| Cursor and key modes | From the newest screen in the window. In a tab without a current screen the writer reads the modes before it sends the key. A program that has just changed a mode gets a key in the old form until its screen arrives, as today between two wakes. |
| `! <cmd>` buttons, `⌘+Click` on a command | The writer reads the screen right before it types, and types nothing when the command is gone from it or when there is no answer. A ⌘+Click compares with the screen of the release. A command that left the screen between the press and the release is typed as it was seen at the press, without its Enter ([terminal input](terminal-input-and-rendering.md)). |
| `⌘+Click` on a link or a file | Does nothing while the old screen of a tab that was just shown is in view. |
| Search | The answer already comes from another thread. The jump to a match becomes a request with a later answer, and an answer for an older query is dropped. |

### How the answer with a screen is read (#314)

An answer of `rustermd` is one line of JSON, an object whose `kind` says what it is. Serde reads such an enum in two steps: first the whole object into a buffer of its own, then the type out of the buffer. For most answers that costs nothing. A screen has one object for each cell, and the buffer made 12,025 allocations for a plain screen of 200x60 where 16 are enough, and took about half of the time of reading.

So the answer to the question for a screen, and only that one, is read straight into its type first. If that does not succeed for whatever reason (an error answer, another kind, a line that is broken or cut), the same line is read as every other answer is, and that result counts. An answer that is not a screen therefore means what it always meant, with the same error text.

- What is sent does not change. A `rustermd` that already runs, such as one of 0.8.1, needs nothing new.
- Both ways to ask do this: the readers of the window, and the queue of a tab that looks before it types.
- Fields that this version does not know are skipped, as before. One difference: what is inside such a field is not looked at any more. Before, a number like `1e999`, half of a surrogate pair or a very deep nesting (128 levels, counted from the start of the line) in there made the whole answer an error. `rustermd` never writes these.

`src/daemon_answer_tests.rs` counts the allocations, compares every kind of answer and thousands of broken lines with the reading in two steps, and has the measurement (`measure_the_answer_with_a_screen`, not part of the suite).

## Keys (part 2, first pull request)

Each tab has one queue for everything that changes it: keys, pastes, mouse reports, text of control commands, size, scrolling, clearing, the acknowledgement, and the checked line of the resume guard. One writer sends them one after the other and waits for each answer. So the order is the order in which the window took them, across all these kinds.

- Two sizes in a row become the last one. Two scrolls in the same direction become their sum. Writes are never joined: Claude Code tells a paste from an Enter by the separate write.
- The queue holds at most `INPUT_LIMIT` (16 MB) of input, the limit of the terminal itself. More is refused, as today.
- The delays before an Enter are part of the queue, so a key typed in between cannot get in front of it.

This queue also corrects three faults that `main` has today:

| Fault | Test in `tests/window_input.rs` |
|---|---|
| A key is typed twice when the connection breaks after it arrived (`abbc`) | `a_connection_that_breaks_neither_loses_nor_repeats_a_key` |
| A key gets in front of the delayed Enter of a `tab send` | `a_key_does_not_get_in_front_of_an_enter_that_waits` |
| Each key stops the window for 4 s when `rustermd` takes 2 s for an answer | `keys_a_paste_a_size_and_scrolling_do_not_wait` |

**Nothing twice, nothing lost.** Today a write is sent again when its answer takes longer than 10 s, although the first one is still on its way. That types it twice. New rules for a write:

- No answer yet: go on waiting on the same connection. It is not sent again.
- The request could not be written completely: `rustermd` does not carry out a line without its end, so it is sent again on a new connection.
- The connection ended after the request: it is not known whether it arrived. `rustermd` counts the writes of a tab (`user_input_seq`). The writer asks for the count on a new connection. Unchanged: it is sent again. Higher by exactly this write: it arrived. Anything else is not known, because another client, an older window or `rustermd` itself may have written too.
- When it is not known whether it arrived, the write is not repeated and counts as failed. A key that is missing can be typed again; a command that ran twice cannot be taken back.
- After a write that failed, the input that waits behind it is dropped, whatever the reason was. Otherwise a command that lost a part would run with the Enter behind it. Sizes, scrolling and Clear stay. The same holds when the connection ends during a scroll, a size or a Clear.
- The questions for the screen and the status before a paste change nothing, so they are asked once more on a new connection.

**Input that is lost is written to the log**, one line for each loss, with the tab and about how many bytes, and never with the text: it can be a password. The same is said once when a tab starts to refuse input.

**The start of a shell** is asked for once too, or a second shell would run without a tab. When the connection ends before the answer, the shell is looked up in the list of `rustermd` by the id of its tab, and only when it is not there the request is sent once more. When there is no answer in time, it is not sent again: the caller hears of an error, or goes on waiting when it is not the thread of the window. The list is asked once and may take 2 s. In `src/sessions.rs` the start has three steps: `asker` and `attach_spawned` belong to the thread of the window, and what is between them, [which reads the disk](#what-the-start-reads-from-the-disk-298) and asks `rustermd`, to any thread.

A tab that has no shell yet and is shown, or starts with the window, takes these steps on three threads (#217); so does a new tab by mouse or key (see [new tabs](#new-tabs-by-mouse-or-key-part-b2)): the window gathers what it knows without the disk, a thread `tab-start` reads the rest and waits for `rustermd`, and the window attaches the answer to the tab with this tab id. It gives up only when the window ends. See [restart-window.md](restart-window.md).

Two rare cases are left:

- After the time limit of 10 s the list is asked once. A shell that `rustermd` starts later than that runs without a tab until the next window attaches it. When the tab was closed and opened again, or started again, meanwhile, there are two shells with one tab id, and the next window can take the late, unused one. So a caller that waits on a thread of its own does not give up while the window runs.
- A tab that was closed and opened again keeps its id. When there is no answer in time or the answer is lost, and the new shell was not started, the lookup can find the old one that is still ending.

**What the user sees while a write waits:** as today, the typed text does not appear, but the window goes on. When it has waited for more than a few seconds, Rusterm writes one line to its log. A hint in the window would need an approved design, so it is a separate issue and not part of 0.8.1.

**Closing a tab** with ⌘W keeps its shell for the undo time. The input that was not sent yet is dropped at once, also a copy that a paste waits for and the Enter of a long command, and it stays dropped when the tab is opened again. A write that was already sent cannot be taken back. **When the tab ends**, at the end of the undo time or at once with `--force`, the queue is emptied, a write that waits is given up, and the tab is closed in `rustermd`. **`rustermd` gone**: the queue fails, and further input is refused. A key does nothing then, and a control command answers `failed to write to terminal: …`, as today.

**A message of another tab** is one item too: a look at the input box, `Ctrl+S`, the message and the Enter, with nothing in between ([message-and-draft.md](message-and-draft.md)).

**The resume guard** compares the count of user input from before its check with the count when it is the turn of its line. The writer asks for the count, and types the line at once when it did not change. So each tab is asked on its own, right before its own line, however many tabs are resumed; keys that the window took earlier are sent first and stop the guard; and keys of another client stop it too. Without an answer nothing is typed. The window marks the tab as resuming only when it hears that the line was typed.

## New tabs by mouse or key (part B2)

⌘T and the buttons and menus for a new tab (also with a chosen sign-in), a chosen row of the tab picker, a new workspace, ⌘⇧T, *Start again* and *Try again*, and the new shell after ⌘W, or the end of a `rusterm tty` terminal, closed the last tab of a workspace. The tab is added to its workspace and shown at once, with no shell, and starts as a saved tab that is shown does (#217): `start_tab`, the thread `tab-start`, and the window attaches the answer to the tab with this tab id and this start. Otherwise the keys right after ⌘T would go into the old tab. The terminal area says `Starting this tab…`, the state that exists; no new text, sign or layout.

A window without `rustermd` starts the shell at once, in the window, as before: there is nothing to wait for.

### What the start reads from the disk (#298)

Before `rustermd` is asked for a shell, the start looks for the shell to use (`~/.local/bin/rush`, `PATH`) and for the plugin for Claude Code, removes the context record that an earlier shell of the tab left (only one that was written before this start began: a tab can be closed and opened again while its first start waits for the disk, and the record of the second shell stays), and reads the Claude settings of the profile. These are about 8 looks at the disk, and one can take most of a second on a busy Mac. They belong to the thread that then asks `rustermd`, and not to the window. This holds for every start with a `rustermd`: a tab by mouse or key, a saved tab that is shown, the pinned tabs, the tab picker, and the commands of [part 3](#commands-that-start-a-shell-or-make-a-worktree).

- The window gives the thread what it knows without the disk: the tab, its folder, its workspace, its profile, the names of the data folders and the switch for the plain terminal, all as they are when the start begins.
- In the meantime the tab is a starting tab as in the rest of this section: it says `Starting this tab…`, keeps what is typed, and can be closed. A tab that was closed does not come back.
- An error, such as no shell that can be used, shows where it did: in the tab, in the tab picker, or as the answer of the command. `tab open` looks for the shell before it makes a worktree, and `ws create` before anything else, so an error still leaves nothing behind. When the caller of `tab open` was told of the time-out by then, no worktree is made.
- The branch of a tab whose shell did not start is read by the same thread.
- When the window has ended by the time the disk answers, no shell is asked for.

A window without `rustermd` starts its shells itself and reads these files itself, as before.

### What is typed while it starts

The terminal area of a starting tab takes the keyboard. In a tab that has no conversation to resume, a key, committed text of an input method and ⌘V are kept in the order in which they came. When the shell is there, they go into the queue of the tab before anything else that waits for it, such as a `tab send` or the line of `--cmd`, so they are not lost, not typed twice and not typed out of order. The keys are encoded then, with the modes of the program that reads them.

- ⌘V takes the clipboard as it is when it is pressed. A ⌘C that is on its way counts as it does in a running tab.
- A composition of an input method is not drawn while the tab starts, only its result is kept, in its place between the keys. A composition goes on when the shell arrives: the terminal is shown, the input field of the start stays, unseen, until the terminal takes its first key, and the committed text goes into the shell once. The keyboard moves to the terminal when the composition has ended. A composition also goes on when another starting tab is shown, and its text goes to the tab that is shown then, as keys do. With a running tab shown it ends, as between two running tabs. Surface does not tell the app when a composition has ended, so this field cannot go earlier; until the first key a screen reader finds two fields named `Terminal input`.
- A click on the starting tab gives the keyboard back to its field.
- With the search bar open the new tab has the keyboard too, and its terminal gets it when the shell arrives, with the open query searched in it. When the user opens or clicks the search bar while the tab starts, the keyboard stays there.
- Other shortcuts act on the window as usual. Nothing that is kept is shown before the shell shows it.
- At most `INPUT_LIMIT` (16 MB) is kept for a tab, as in its queue. More is refused and written to the log.
- A tab that resumes a conversation takes no keys, as for #217: a key before the resume line would stop the resume. This is so for a reopened Claude tab, and for *Try again* in a saved Claude tab whose shell did not start.
- *Start again* in a tab whose program ended gets a new plain shell, without a conversation, so it keeps what is typed.

Kept input is not saved. Whenever it is dropped, one line goes to the log with the tab and about how many bytes, and never the text.

| While a tab starts | What happens |
|---|---|
| The tab is closed with ⌘W | The kept input is dropped. The shell is closed when it arrives, as for #217. The conversation of a resuming tab stays in the list of closed tabs, and ⌘⇧T starts it with a new shell |
| It is closed by a command, or with its workspace | The same |
| Its profile is to be removed | The removal is refused: a tab with a shell that is on its way counts as in use |
| The tab or its workspace is moved or renamed | The answer finds the tab by its id, so nothing changes |
| Another tab or profile is shown | The keys that follow go to that one. The kept input stays with its tab and is typed when its shell is there; the answer does not take the keyboard |
| Two or more new tabs one after the other | Each has its own start and its own kept input |
| The shell does not start | The tab says so, as before. The kept input is dropped. A tab that ⌘⇧T brought back is in its workspace with *Try again*, so it is not lost, and it keeps its conversation |
| `rustermd` answers late, or the answer is lost | The thread goes on waiting, and asks only once (see [one shell for one tab](#keys-part-2-first-pull-request)): one tab never gets two shells |
| It is closed and brought back, so it has two starts | The current start gives the tab its shell. A shell that another start found is closed when the current one is heard and no tab has it: after a lost answer both can find the same shell |
| The window is quit or restarted | The quit question counts the tab. The kept input is dropped. The saved tab is started again by the next window, or it finds the shell that `rustermd` started for it by the tab id |
| A `tab send` or `msg send` by tab id names it | A plain shell tab makes the command wait for the shell, as for part B1. A resuming tab holds the text, as for #217. A command that names it by its name or number is refused with `has not started`, because it has no shell yet |

## Control commands (part 3)

A command has up to three steps. The window thread finds the tab and checks the rights, a worker asks `rustermd` or runs git, and the window thread applies the result. Commands that need no worker (`tab list`, `tab status` and the like) answer from the mirror at once, with no request. `workspace list` and the other commands that answer with a workspace need a worker for one thing, the kind of its folder.

- Answers and errors keep their text.
- Commands of one connection stay in order, because its thread waits for each answer. Text for one tab is ordered by its queue.
- The third step looks the workspace and the tab up again by their ids, as they may have moved or closed in the meantime.
- **A caller that gave up**, after 15 s or because it ended: a command that has not begun is not carried out, and text that still waits in the queue is not typed. What has begun is finished. The error after 15 s says which of the two it is: "nothing was done" (for a text "nothing was typed") or "it may still be carried out". A caller has to keep its connection open until the answer.

There are two pull requests:

- **A: commands that need no third step.** `tab read`, `ws discover` and `tab send`. `tab send` answers when the text is written, also without Enter; before, it answered when the text was in the queue. When the text is lost on the way, the answer is the error `failed to write to terminal: ...`, and it says whether a part may have arrived.
- **B: commands that start a shell or make a worktree**, and the tab picker. They need the third step. Details follow.

### Commands that start a shell or make a worktree

`tab open`, `ws create`, `tab reopen`, the new shell after `tab close` closed the last tab of a workspace, and a command for a plain shell tab that has no shell.

1. **Window:** the checks, the profile and the workspace.
2. **Worker:** what `rustermd` is asked for ([which reads the disk](#what-the-start-reads-from-the-disk-298)), the folders, git, the look for a tab that can be used again, and the start of the shell. It waits for `rustermd` as long as the window runs.
3. **Window:** the profile and the workspace by their ids, then the tab (`attach_spawned`). A line of `--cmd` goes into the queue of the tab, and the answer comes when it is written.

Two of them start their shell as a [saved tab that is shown](#every-call-from-the-window-thread-to-rustermd-or-git) does, so the tab is there at once in the state "starting": the new shell after `tab close`, and a plain shell tab that a command names. The command is answered when the tab has its shell. `tab open --reuse` on a saved Claude tab that has not started starts it in the same way, so it resumes its conversation and never gets a plain shell; its answer does not wait for the shell. A window without `rustermd` starts each shell in step 3.

A workspace has an id for this. It is a number that is used once in a run. It is not saved, is another one after a restart, and never goes out over the control socket. The profile that is shown does not change between the steps.

| In the meantime | What happens |
|---|---|
| The workspace was moved or renamed | The tab goes to that workspace |
| The workspace or the profile was closed | The new shell is closed, and the answer is an error |
| The caller was told of the time-out | A shell that was not asked for is not started. One that has no tab yet is closed; nobody can have used it. A tab that is there stays |
| The caller closed its connection | Everything is finished and the tab stays, so a script that sends and leaves gets its tab |
| Another call with `--reuse` opened the tab | The new shell is closed, and that tab is the answer |
| The shell does not start | The answer is an error and there is no new tab. `tab reopen` is different, see the next two rows |
| `tab reopen`, and it is known why there is no shell, such as a folder that is gone | The tab opens as a failed tab with its name and its conversation, as with ⌘⇧T, and the answer has the reason in `shell_error`. The next `tab reopen` takes the next older tab. The CLI prints "Its shell did not start" with the reason and exits with 0, because the tab is open |
| `tab reopen`, and nobody knows whether there is a shell: a time-out, a lost connection, a workspace that was closed, no thread | The answer is an error, and the tab goes back to its place in the list of closed tabs |
| A dialog or a private sign-in opened | The tab opens without focus |

A closed tab that `tab reopen` has taken is always in one place: in the list, on its way (the saved file has it then) or in its workspace. After a time-out it is still on its way until `rustermd` has answered, and the error says so: until then `tab reopen` takes the next older tab.

The error after 15 s names what exists by then, the worktree and its branch or the tab, and says that a second try can make a second tab. Rusterm removes no worktree and no branch.

**git** runs with the guards of [`wt new`](new-work.md#branch-and-base) and has 60 s for all its calls in one command. The caller hears after 15 s that git still works. At the limit the process group gets SIGTERM and 3 s later SIGKILL. After SIGTERM git removes a worktree that it has not finished; only the branch stays, and the next call uses it. After SIGKILL a folder that is not complete can stay. A later call refuses it and names the folder, see [new-work.md](new-work.md#a-worktree-that-is-not-complete) for how it is known. Rusterm deletes only what git made in this call, and leaves that to git.

**One worktree at a time** is made in each repository, or a second call would find the folder of the first one half filled and start a shell in it. The lock is a `flock` on the common git folder, so it writes no file and holds between processes, also for `wt new`. The wait for it counts into the 60 s, and its error says that another worktree of this repository is being made. A worktree that is there is taken without a wait when it is older than 10 minutes. A newer one is taken when nobody makes a worktree in the repository: its files are there before its `post-checkout` hook runs, and an agent must not start in a folder that the hook still sets up. When such a call has to wait for more than 15 s, its error says that the worktree is there and what the call waits for. The 10 minutes are longer than git may work for Rusterm, but `wt new` and git by hand have no limit: a worktree whose hook runs for longer than that is taken before the hook is done. The descriptor is close-on-exec: a program that a hook leaves behind must not keep the lock. git that somebody runs by hand does not take it.

### The tab picker

It opens at once, with its text field and what the window knows: the last result for this workspace, or the folders of its open tabs. A new worktree is made by a worker, and its shell is then started by a second one; the picker stays open until that shell runs, so that what is typed does not go into another tab. Choosing a row starts its shell as ⌘T does, see [new tabs](#new-tabs-by-mouse-or-key-part-b2). A worker looks at the disk when a workspace is shown for the first time, when it is shown with another folder, and each time the picker opens. New entries come at the end, and those that are gone leave. The entry that has the keyboard keeps it, also when one above it leaves; when that entry itself is gone, the keyboard goes back to the text field, or to the first entry, so no other worktree is taken for it. What was typed stays too. While the kind of the folder is not known, the text field is there; when the folder is no repository, it goes away. The path under the field comes from the result and not from the disk.

While a worktree is made, a second Enter does nothing. Escape closes the picker, git goes on, and no tab opens after that.

## Small waits (part 4, first step)

These do not start a shell, so they need no state "starting". Nothing new is seen.

**The switches of the telemetry panel** go to one background thread, which sends them in the order in which they were made. Of two values for the same switch that still wait, only the newer one is sent. A reset is always sent. Until the answer is there, the panel shows what was pressed and not an older value that `rustermd` tells meanwhile, so the next press starts from the right one. One piece of news after the answer can still be from before it; the next one counts, also when rush has refused the switch. A window that closes gives them the same last second as the layout.

**Removing a profile.** A worker asks `rustermd` whether an agent of the profile still works. Nothing is removed before the answer is there. Then the window looks again, because a tab can have been opened in the meantime: the same conditions hold as at the press. The profile is removed only when the question is still open for the same profile. Cancel and Esc take the removal back. While the answer is on its way, a second press does nothing.

**Two looks at the disk.** They had no limit, so a network drive that does not answer stopped the window.

- `kind` in the answers of the `workspace` commands is found out by the control worker. The command itself is carried out in the window as before. When the disk does not answer, only the caller waits, until its time-out.
- The path of a new worktree in the workspace settings comes from a look on a thread, once when the settings open. The line is there when the answer is. Another choice of "Worktree location" changes it without the disk.

## Every call from the window thread to rustermd or git

| Call | Where it comes from | New way | Part |
|---|---|---|---|
| `snapshot` | wake, showing a tab, scrolling, resizing, search, `! <cmd>` buttons | mirror | 1 |
| `program_status` for exit, status, folder, branch, pid | wake, `tab list`, `tab status`, closing, parking, quit question, process list | mirror | 1 |
| `text_between` | copy | asked for in the background | 1 |
| `text_between` | double click, links | the shown screen, which has the rest of a wrapped line | 1 |
| `snapshot`, `program_status` when a tab is attached | start, new tab, reopen | the answer of the start or of the list has the state; the screen comes from the reader | 1 |
| `search` | Find | in the background already | – |
| `write_user`, `acknowledge_status` | keys, paste, mouse, buttons, resume | queue of the tab | 2 |
| `resize`, `scroll`, `scroll_to_bottom`, `scroll_to_match`, `clear_scrollback` | layout, wheel, Find, Clear | queue of the tab | 2 |
| `user_input_seq` | resume guard | mirror and queue | 2 |
| `close_session` | closing a tab, end of the undo time | queue of the tab, as its last item | 2 |
| `write_user` | `tab send`, `msg send` | queue, the answer is sent when it is written | 3 A |
| `write_user` | `tab open --cmd` | the same | 3 B |
| `tail_lines` | `tab read` | control worker | 3 A |
| `discover_workspace`, which only reads files | `ws discover` | control worker | 3 A |
| `ensure_worktree`, which runs git, and `discover_workspace` | `tab open --worktree`, tab picker | worker | 3 B |
| `spawn_session` | `tab open`, `ws create`, `tab reopen`, a command for a tab without a shell | control worker, then attached | 3 B |
| `spawn_session` | new tab (also a chosen row of the tab picker, and the shell after ⌘W closed the last tab of a workspace), new workspace, ⌘⇧T, Start again and Try again, a saved tab that is shown | worker; the tab is there at once in the state "starting" and, without a conversation to resume, [keeps what is typed](#new-tabs-by-mouse-or-key-part-b2) until its shell runs | 4 |
| `save_layout`, `set_auto_nudge` | every change of tab, every change of the status of an agent | a background thread for each, only the newest value | 1 |
| `set_telemetry_open`, `set_gate`, `set_debug`, `reset_stats` | telemetry panel | a background thread, in order | 4, first step |
| `pipeline` (`CheckIdle`) | removing a profile | worker, then a second look in the window | 4, first step |
| the kind of a folder, which only reads files | `workspace list` and other `workspace` commands | control worker | 4, first step |
| the check of a folder and its worktree layout, which only read files | `workspace create`, and `workspace update` with a new folder | control worker | 3 B for `create`, then `update` |
| the name of a folder after its symlinks, which only reads the path on the disk | `workspace update` that clears a name | control worker | #228 |
| the shell, the plugin, the context record and the Claude settings for a new shell, which are files | each `spawn_session` above | the worker that asks for the shell | #298 |
| the main checkout of a folder, which only reads files | workspace settings, each time they were drawn | a thread, once | 4, first step |
| the checkout of a folder for the [pull request line](pull-request-lookup.md#the-window-does-not-read-the-checkout-itself-298), which only reads files | a switch to a tab of an agent while the Inspector is open, an answer that came in or expired | a thread, only the newest folder | #298 |
| `shutdown` | Stop all | worker | 4 |
| `hello`, `status` | start of the window | stay: before the first frame, see [how long that can take](#a-rustermd-that-greets-and-then-does-not-answer-322) | – |
| the first `save_layout` | start of the window | the thread for the layout, [as each later one](#the-first-layout-352) | #352 |
| `subscribe`, with the `hello` before it | start of the window, a subscription that broke | the thread of the subscription | #322 |
| `spawn_session` for saved tabs | start of the window | stays: before the first frame. #217 changes it. | – |

## The layout and the Auto-Ask switches

`rustermd` keeps the layout of the tabs for the next window. The window sends all of it with each change of tab and each change of the status of an agent, so with many agents this is the most frequent request. Each of the two has a place for one value that waits. A newer value takes the place of the one before, and the next is sent only after the answer for the last one, however long that takes. So an older value never replaces a newer one.

The switches also name the tabs that were closed with ⌘W and whose shell still runs, as off: nobody sees such a tab, so nothing may be typed into it. Without that, "off" for a tab that is closed right after it could be skipped, because the newest value no longer had the tab. A tab that is opened again gets its own switch back.

`rustermd` has the layout only in memory. A stop of `rustermd` therefore waits for no layout: the tabs come back from `workspaces.json`, which has a writer of its own.

## Frames without a visible change (#234)

A value that reaches the window costs a rebuild of the view and a frame, also when it changes nothing: Surface asks for the frame when the wake arrives, before a receiver has run. A frame can make the window's thread wait for the display, up to 33 ms at 30 Hz. So what changes nothing must not be sent to the window, and this is decided on the thread that has the answer, not on the window's thread.

| What arrives | When the window hears of it |
|---|---|
| The first answer for a tab | Always |
| The state of the shown tab | When the exit, the report, the folder, the branch or the process is another one than before |
| The state of a hidden tab | The same. But when only the title, the message, the progress or the number of subtasks of the report is another one, it waits, see below |
| The screen of the shown tab | When it differs from the last one |
| The first current screen of a tab that was just shown | Always: until then the wheel and the pointer do nothing |
| `rustermd` is gone, or is there again | Always; when it is there again, every tab is read again and tells the window |
| A state that was read for the resume guard | When it is another one, also when only the details of a hidden tab are |
| An answer of a search, a jump, Clear or a copy | Always; it has its own wake |

**Reports of a hidden tab.** Only the Inspector shows the title, the message, the progress and the subtasks of a report, and it shows the tab in view. Go to tab, the tab list, the sidebar, tooltips and Auto-Ask do not use them. A notice has the summary in its text, but it is made only when the state changes, and that wakes the window at once. So for a hidden tab they do not wake the window by themselves. The window takes them

- with the next value of any tab or of the system metrics,
- at once when the tab is shown,
- 5 s after the first of them at the latest, with one wake for all tabs,
- before it ends, so `workspaces.json` has the newest summary. After a crash the summary there can be up to 5 s older than before this change.

`tab list`, `tab status` and MCP read the newest state themselves and are never late. A view that will show one of these values for a hidden tab has to change this rule.

A redraw that is missing is worse than one too many. In doubt the window is woken.

A wake of a hidden tab also did other work, which must go on without it: the search for the Claude session of the tab is asked for by the reader thread, for every answer, also for one that wakes nobody.

**Measured** (`numbers` in `tests/window_redraws.rs`; each tab gets 19 lines in a second for 2 s; "same" are the frames that look exactly like the one before; the wakes of the system metrics are counted too):

| Tabs | Frames before | Same | Frames after | Same |
|---|---|---|---|---|
| Quiet window, 4 s | 2 | 0 | 2 | 0 |
| Shown tab, output (38 lines) | 39 | 0 | 39 | 0 |
| Shown tab, the same line each time (38 lines) | 39 | 15 | 39 | 15 |
| Shown tab, a line with a report of the progress (37 or 38 lines) | 59 | 35 | 38 | 14 |
| 8 hidden tabs, output | 4 | 3 | 1 | 0 |
| 8 hidden tabs, reports of the progress | 43 | 41 | 3 | 0 |
| Subscription broke, 9 tabs read again | 4 | 3 | 1 | 0 |

The same line each time still gives a frame: the text moves up by a line, and the positions of a selection and of the scrollback move with it. So the screen is another one, although it looks the same.

Plain output already cost one frame for the shown tab and nearly none for a hidden one: a terminal announces output once until its screen is read, and nobody reads the screen of a hidden tab. `rustermd` also announces a report only when it differs from the last one. What was left were reports: in the shown tab the report and the output of one line were announced apart, and in a hidden tab the progress, the title, the message and the number of subtasks change nothing that the window shows.

**Counting.** `src/redraws.rs` counts the frames and the values by their source, in a build with debug assertions. `RUSTERM_COUNT_REDRAWS=1` has such a build print the counts every 10 s. They hold no text of a terminal. Frames are counted where Surface starts to lay one out. In the real window that can be more than the frames on the screen: since v0.19.0 Surface also lays out when it then has no frame to draw on, and for a click, the wheel or a key that Surface handles itself, such as an arrow in a menu, while it holds a redraw. So compare the values by source between two versions of Surface, not the frames. The test harness draws once for each wake; the real window draws once for all wakes in one frame time. So the numbers of a test are the most that the real window draws for these wakes. They do not show how long a frame waits for the display.

## When Surface holds a redraw (#233)

Since Surface v0.19.0 a redraw does not wait until a late GPU has finished its frames, and on macOS it waits at most 2 ms for a display that has no room for a frame. The redraw is held until a frame can be shown, and then draws the newest state.

- Everything that reaches the window by a wake waits with it: 100 ms at most while the display is late. After that, and while the GPU is late, the wakes run without a frame, about 60 times in a second at most.
- This is true for control commands, the end of a program, answers of `rustermd` and the steps of a quit or a restart. Their own limits are 5 s and more, so none of them is urgent. Before v0.19.0 the same wait had no limit and also stopped the keys.
- Input is not held. For a click, the wheel and the keys that Surface handles itself, such as an arrow in a menu, it first lays out the newest state. Keys that the terminal takes, shortcuts, typed text and input methods need no layout.
- The hooks `animation_frame`, `cell_grid_fit_changed` and `node_geometry_changed` can run without a frame on the screen. The size of the terminal and the place of the tab strip come from the last two. Both take the newest value and count nothing.

What can still wait on the window's thread:

- `Surface::configure`, at a new window size and after the surface of the window was lost or is outdated. Since Surface v0.20.0 a lost or outdated surface is configured in the redraw that finds it, at most once in each redraw. No redraw configures while a frame is still in flight.
- Submit, present and making a resource, inside the driver.
- The end of the window: the GPU is dropped before the window, and wgpu 24 waits up to 6.3 s for the last frame. When that is not done by then, wgpu panics.

Since Surface v0.20.0 the new glyphs of a frame, such as Chinese input, reach the GPU through one staging buffer that Surface keeps. Before, each new glyph made a new GPU buffer (chrischeng-c4/surface#586). A frame with more new glyphs than the buffer holds still makes a larger one, and a glyph atlas that grows makes some too. Drawn without a window, a frame with 400 new Chinese characters took 18.4 ms, before 21.3 ms (release build, median).

## Shutdown of the window

Closing the window does not stop `rustermd`. The input in the queues, the last layout and the end of tabs that were just closed are still sent, for at most one second in all. After that the window ends and the rest is lost; the last keys before a quit then get lost only when `rustermd` is late by more than that. The readers hold nothing that has to be saved.

## Tests

A stand-in passes each request on to a real `rustermd` in the test, and the test sets how long each kind of request is held. No test makes real load.

- Every request takes 2 s: a control question, a key and showing another tab each take less than 100 ms, and the window thread made no request.
- Many changes during one fetch: one more fetch, and the last screen is shown.
- Keys, pastes, a control command, a size and scrolling in one queue arrive in order.
- The connection ends before, during and after a write: each byte arrives once.
- A tab is closed while a write waits: the rest is not written, and nothing hangs. The same for a tab that is closed with ⌘W and opened again.
- A write of which nobody knows whether it arrived: what waits behind it is not typed.
- The layout is held: a change of tab does not wait, and the last layout arrives, also at a quit.
- The wheel and the pointer on the old screen of a program that ended type nothing.
- Output and a new size together: the last screen has the new size and the last output.
- The resume guard does not type when a key came first, from this window or from another client.
- A paste, a send and a button on a screen that is late or was never read; a copy in one tab and a paste in another; a subscription that broke (`tests/window_late.rs`).
- Control commands with late answers: `tab read`, `ws discover` and `tab send` do not stop the window, a text is "sent" only when it is written, and what a caller gave up is not carried out later (`tests/control_waits.rs`).
- Commands that start a shell, with a `rustermd` and a git that take 2 s: the window goes on, and each row of the table above (`tests/control_starts.rs`). The tab picker: `tests/quick_tabs.rs`. A hook that sleeps, one that leaves a program behind, and two worktrees with one name at once (`tests/worktree_guards.rs`).
- The telemetry switches, removing a profile, and the two looks at the disk (`tests/small_waits.rs`).
- New tabs by mouse or key with a `rustermd` that takes 2 s: each action is answered in less than 100 ms, the window thread makes no request, and what is typed right after it arrives in the new tab in order; and each row of the table above (`tests/new_tabs.rs`).
- The disk is late when a tab starts, with a stand-in for the choice of the shell that waits: the window goes on for a new tab and for each command, the choice is never made on the thread of the window, a tab that was closed does not come back, and an error shows where it did (`tests/start_disk.rs`).
- Find, Next and Clear with late answers; an answer for an older query is dropped.
- A stand-in that takes a subscription and never answers, that answers in pieces, late, or together with the first news, and that ends each subscription (`src/subscription_tests.rs`). A window whose subscription is not answered shows its tabs, and later what they printed meanwhile (`tests/subscription_late.rs`).
- A `rustermd` that greets the window and then does not answer, or is stopped: nothing is started, no layout is stored, and the next start has the tabs (`tests/start_silent.rs`).
- The first layout is held: the first picture and the text of the shown tab come at once, a new tab starts, and the layout arrives later, also after a connection that ended and at a quit right after the first picture. The window thread asks nothing after the status (`tests/start_held_layout.rs`).
- The lock of the readers is held: a build that shows and hides no tab does not wait. A tab without news wakes no reader when it is shown. After a broken subscription, and after it was attached again, the shown tab gets its screens (`src/window_transport.rs`).
- The wakes are held for 100 ms and for 1 s: commands are done once and in their order, a program that ended is shown as ended, a quit does not wait, and a key right after a change of tab goes to the new tab (`tests/held_redraws.rs`).
- An equal answer, and a report of a hidden tab that the window does not show, give no frame; the newest one is there when the tab is shown, after 5 s and at a quit (`tests/window_redraws.rs`, `src/window_transport.rs`).
