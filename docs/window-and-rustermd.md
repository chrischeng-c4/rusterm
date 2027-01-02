# The window never waits for rustermd

Design for #174. Implemented on `main` (`src/window_transport.rs`, `src/daemon.rs`, `DAEMON_PROTOCOL_VERSION = 2`); parts below describe the original PR breakdown. The first one has the screens and the input queue: a paste, a button or a resume is only safe on a late screen when a worker looks again right before it types, and that worker is the queue. The part about GPU buffers is chrischeng-c4/surface#583 and not in here.

Moments in which the window, a key or a picture was late are kept in a file: see [slow-record.md](slow-record.md).

## The problem

One thread draws the window and takes the keys, the pointer and the control commands. Without this change this thread also asks `rustermd`, and waits for each answer:

- `Live::refresh` fetches the whole screen as JSON and parses it.
- Each key is two requests, `acknowledge_status` and `write_user`.
- Each wake of a tab asks for its state twice, and `tab list` asks twice for each tab.
- `tab open` runs git and starts the shell.

All of them share one connection, locked from the question to the answer. So the window stops for as long as `rustermd` is late: 0.5 to 4.2 s was measured on a busy Mac, and up to 10 s, twice, is possible, because a read gives up after 10 s and is tried once more.

## The rule

**After the first frame, the thread of the window makes no request to `rustermd` and runs no git.** It reads what it knows, leaves work in a queue, and hears of the result by a wake.

A build with debug assertions counts the requests that this thread makes, and the tests require that the count stays 0. The questions of the start are on a thread of their own too, so the first frame does not wait for them ([a picture before the answers](#a-picture-before-the-answers-352)). The subscription does not wait there either, because it is the one question that `rustermd` can leave open while it answers all others ([below](#the-first-answer-to-the-subscription-322)).

## Threads and connections

| Thread | How many | What it does |
|---|---|---|
| Window | 1 | Draws, takes input, reads the mirror of a tab, puts work in queues |
| Start (`start`) | 1, until `rustermd` has answered | Asks the [questions of the start](#a-picture-before-the-answers-352) |
| Subscription (`rustermd-sub`, exists today) | 1 | Subscribes, at the start and after a break, hears the wakes of `rustermd` and marks the tab as changed |
| Screen reader | 2 | Fetches the state and the screen of changed tabs that are shown |
| State reader | 1 | Fetches the state, without the screen, of changed tabs that are hidden, or in a [window that nobody sees](#a-window-that-nobody-sees-329) |
| Tab writer (`tab-input`) | 1 for each tab with work, ends 2 s after its queue is empty | Sends the queue of one tab in order |
| Layout, Auto-Ask switches | 1 each while there is something to send | Sends the newest value; values in between are skipped |
| Control worker | 1 for each command that has to wait | `tab read`, `tab send`, `tab open` and so on |
| `awake` | 1 | Tells macOS while there is work, so that a hidden window is not held back ([app-nap](app-nap.md)) |

Two screen readers, so that the tab the user switches to is fetched also while the answer for the tab before is late. A tab has at most one fetch on its way.

**Who owns a connection.** `DaemonClient` keeps a small pool. A request takes an idle connection or opens one, uses it alone, and puts it back after a complete answer. So two threads never wait for each other's answer. After an error or a timeout a connection is closed and never used again: a late answer on it could be taken for the answer to the next question. At most four idle connections are kept. An idle tab costs no thread and no connection. At most 24 writers have a request on its way at the same time; the others wait for their turn. One pair of threads and connections for each tab was rejected: a window with 137 tabs would need more files than the 256 that macOS gives an app ([open-files](open-files.md)).

`rustermd` serves each connection on a thread of its own and does not change for this. The fix works with a `rustermd` that already runs, so no tab has to stop for it. The protocol stays as it is.

### How `rustermd` waits for a connection (#367)

Every new connection begins here: the subscription, the status at the start of the window, the queue of a tab that has work again after a pause, and each `rusterm` command that asks `rustermd` itself. Before, `rustermd` looked for one every 15 ms, so each waited for up to 15 ms, and `rustermd` woke up 66 times in a second also when nobody was there.

Now it sleeps until macOS says that somebody connects, or until it is told to stop. The control socket of the window does the same.

- **A stop wakes it, whoever asks for it**: the request `shutdown`, SIGTERM and SIGINT, or the end of the server in a test. All of them go through `DaemonState::shutdown`, and that writes to a pair of sockets which the loop listens to. It does not need the path of the socket. Before, a stop connected to that path, and when the file was gone or belonged to another `rustermd` by then, the wake went nowhere or to the wrong one.
- **An error that stays**, such as no more open files, does not keep the thread busy: it waits 100 ms (`ACCEPT_PAUSE`) before it tries again. Each try without a free file costs one waiting connection, so about 10 in a second: macOS closes it, and the one that asked sees the end of the connection and can try again. The others stay in the queue of the socket meanwhile, and those that are left when files are free again are served.
- **At the end `rustermd` removes the socket file only when it is still its own.** It remembers the file that it made. Before, it removed whatever was at the path, and a newer `rustermd` with its tabs could not be reached any more.
- The start with the file of an earlier `rustermd` and the check of the user on the other end are as they were.
- A stop and its two threads are [below](#how-rustermd-waits-for-a-stop-372).

This is in `rustermd` alone, so the user has it after the next start of `rustermd`.

### How `rustermd` waits for a stop (#372)

Two threads wait for a stop: `rustermd-signal` for SIGTERM and SIGINT, and `rustermd-stop-limit` for the start of any stop, from which it counts the time limit. Before, each looked every 50 ms, so an idle `rustermd` woke up to 40 times in a second for them.

Now both sleep until there is something to do. An idle `rustermd` without a tab, or with quiet shells, woke 37 times in a second before and does not wake now (release build, 60 s). With a tab of `rush` it still wakes twice in a second to ask the daemon of Rush.

- **The signal handler writes one byte** to a pair of sockets that is made before the handler is set. It does nothing else: a signal can come in the middle of any call, also of one that holds a lock. `rustermd-signal` sleeps in a read at the other end. A signal that comes during the start waits there until the thread reads it. The write does not block; when the buffer is full, a byte is there already, so no signal is lost. The handler puts back `errno`, which the interrupted call may be about to read.
- **A program in a tab gets nothing of it.** Both ends close when a program starts, and a handler that is set is the default again there. `rustermd` changes no signal mask.
- **The time limit sleeps on a condition** of the state. `DaemonState::shutdown` wakes it before it waits for anything, so it counts also when that stop hangs, whoever asked for it: the request `shutdown`, a signal or the end of the accept loop.

This is in `rustermd` alone, so the user has it after the next start of `rustermd`.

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

### A window that nobody sees (#329)

The tab in view counts as shown also when the window is covered, minimized or on another Space. Each new screen of it was fetched for nobody, about 11 times in a second while an agent draws its spinner. Measured in an optimized build, window and `rustermd` together: about 3 % of a core for a screen of 143x41 and about 14 % for one of 287x158, most of it to make, send and read the screen. The build and the layout of the view after it were 1 to 1.5 %.

So while macOS says that no part of a window of the app is seen, **the screen of the tab in view is read at most once in a second**. `src/seen.rs` hears it from macOS (`NSApplication.occlusionState`) and tells the readers.

- **The tab goes on to be the shown one.** Nothing else that asks which tab is shown changes: notices, the size, the keyboard, a tab that starts. Hiding the tab instead was rejected: a tab that starts waits for its screen, and would wait until somebody looks.
- **Its state does not wait for its screen.** The state reader takes it, as for a hidden tab. A change of the state wakes the window at once, so notices, the list of tabs and the hold against App Nap ([app-nap](app-nap.md)) do not wait for the second to pass. The one state reader is shared with all hidden tabs: behind an answer of `rustermd` that is late, the state of the tab in view can be up to about one second later than in a window that is seen, and then comes with its screen. What only the Inspector shows waits, as for a [hidden tab](#frames-without-a-visible-change-234).
- **`rustermd` does less too.** It announces output once until the screen is read, so a program that prints without a pause costs one screen in a second.
- **When the window is seen again**, the screen is read at once. Until it is there, the last one is in view, at most a second older than it would have been, and the wheel and the pointer do nothing, as in a tab that was just shown.
- A screen that was never read, and that of a tab that was just shown, do not wait.
- **A shell that starts** can have an empty first screen. Its tab then shows "Starting this tab…" for up to a second longer. Keys, `tab send` and the resume line do not wait for the end of that: they go by the shell and by what Claude reports. Only the next group of pinned tabs starts up to a second later, and so does the answer to a held text that its conversation was not resumed.
- `tab read` and `tab send` ask `rustermd` themselves and never see an old screen.
- **A key or the wheel in the terminal**, or a click in a program that takes the mouse, shows that the window is in use. The tab is then read at full speed, whatever macOS says, and whatever else goes by `src/seen.rs` hears it too. What happens when a message of macOS is wrong or lost is in [app-nap](app-nap.md#when-macos-is-wrong-about-a-hidden-window).
- Until macOS says something, the window counts as seen. A window without `rustermd` reads its screens as before.

Measured with an agent at work in the tab in view, window and `rustermd` together, one run of 15 s each, in milliseconds of processor time in one second (10 = 1 % of a core):

| Screen | Seen | Not seen |
|---|---|---|
| 143x41 | 33 | 7 |
| 287x158 | 132 | 19 |
| 143x41, 50 tabs at work | 41 | 14 |
| 287x158, 50 tabs at work | 163 | 26 |

From the moment that the window is seen again until its newest screen is laid out it took 7 ms (143x41) and 32 ms (287x158) in the middle of 15 tries, and 82 ms at most.

The build and the layout of a hidden window were left as they are. With 10 working tabs they take 0.2 % of a core, with 50 tabs 0.6 %, and the size of a terminal comes from the layout. `tests/wake_cost.rs` has the measurement. The numbers above are from its tests one by one, each in a process of its own, on a busy Mac:

```text
cargo test --release --test wake_cost -- --ignored --nocapture --test-threads=1 share_in_a_small_window
```

### The first answer to the subscription (#322)

`rustermd` answers a subscription with "ok" and then sends news when there is some, which can be hours later. So the wait for news has no limit, but the wait for the "ok" needs one. It had none: with a `rustermd` that took the connection and did not answer, the window stayed without a picture for ever, or got no news any more after a break.

- **The limit is 10 s for the whole "ok"**, as for other answers. It is not a limit for each read, because an answer that comes in pieces would start it again with each piece.
- **After the "ok" there is no limit.** The limit belongs to the socket and not to one copy of it, so taking it off once is enough for all of them. News that arrive together with the "ok" stay in the buffer and are heard first. macOS refuses to change the limit of a socket whose other end is gone; that is no error here, because what has arrived can still be read, and after that the end is seen at once.

**The window does not wait for it at the start.** A limit alone would still be 10 s without a picture. So `Listener::start` returns at once, and the thread `rustermd-sub` subscribes, in the same way as after a break: greet, compare the process with the one that the window greeted first, subscribe, mark all tabs. The marks are needed because tabs may have changed before the subscription was there.

Until then the tabs are there and take input. Each one shows the screen that was read when it was attached. New output by itself shows when the subscription is there; a resize or a scroll reads the screen before that too. This is what a subscription that broke looks like too, and nothing new is shown to the user.

When the subscription fails, the window tries again after 1 s, for as long as it is open, and writes one line to the log for the first of these failures. Before this change an error at the start made the window go on without `rustermd`, with shells of its own, although one ran and had the tabs. Only the guard before a resume then kept their Claude conversations from being resumed a second time.

**A subscription that ends right after its "ok"** is not opened again at once: from one "ok" to the next try it takes at least 1 s. Without this pause a `rustermd` that ends each subscription would keep the thread busy without rest.

### A `rustermd` that greets and then does not answer (#322)

The window asks for the status before it has tabs, with the list of the running tabs. **No answer does not mean that there are no tabs.** A window that took it for that would start all saved tabs beside those that run, and store a layout without them. So the status belongs to the question whether there is a `rustermd` (`start_window::ask`), and an error in it leads to the same places as one in the greeting:

| After the greeting | What the window shows |
|---|---|
| It does not answer within 10 s, or answers something else, and still listens | "Rusterm cannot reach rustermd", with "Try again". Nothing is started or stopped. |
| A stop of it has begun | "Your tabs are still ending". The window waits, as when it is opened during a stop. |
| Nothing listens any more | A window with shells of its own, as without a `rustermd` |

The process id of the subscription comes from this answer too, so the window never takes the news of another `rustermd` for those of its own tabs.

**`rustermd` registers the subscriber, then says "ok"** (#348). A change that comes while the "ok" is on its way is kept and pushed right after it. The other order told it to nobody. A subscriber whose "ok" cannot be written is taken out again. So is one whose window has gone: a thread reads the connection, on which a window sends nothing more, and ends with it, so nothing is polled and a window that sleeps with the Mac stays. The lines on the wire are the same, so a window and a `rustermd` of different versions work together.

**Limit:** a stop that begins after the status, while the window is being set up, is seen too late. Its tabs then say "Try again", and that works only after Rusterm was opened again.

**How long the tabs can take.** Normally these questions take a few milliseconds. In the worst case, when each answer comes just within its limit:

| Step | At most |
|---|---|
| Wait for a stop that has begun | 1.3 s |
| Greeting, a pause of 0.5 s, and a second greeting | 20.5 s, and up to 10 s more when a `rustermd` has to be started |
| Status, asked once | 10 s |
| [The end of tabs that were closed before the last window ended](restart-window.md#closed-tabs-stay-closed-291), all together, only when there are any | 1 s |
| Sum | about 33 s, or 43 s with a start |

A `rustermd` that does not answer at all gives the message after about 21 s, and one that freezes after the greeting after 10 s. One that freezes after the status does not hold the tabs back, except for 1 s when there are closed tabs to end. The subscription is not in this sum any more, and neither is the first layout (see [the first layout](#the-first-layout-352)). The first picture is not in it either: see [a picture before the answers](#a-picture-before-the-answers-352).

### The first layout (#352)

The window used to send its layout once before its first frame, and to wait for the answer, up to 20 s. Then the thread for the layout sent the same layout again. Now only the thread sends it, as soon as the window is set up.

- Nothing in the window reads this answer. What the window shows comes from the status that it already has.
- **A `rustermd` that has no layout yet** (it has just started, or its tabs were opened by the CLI) goes on without one until the request arrives. That is the state that it had before the window was opened. A second window that asks in this time takes the workspaces from `workspaces.json`, as every first window does, and a `hive` command that comes neither from a tab nor with a profile counts for the Default profile.
- **A `rustermd` that has a layout** keeps the old one for that time.
- A layout whose connection ends is sent again by the thread, once, and a quit waits for it as for each later one.
- The status still comes first. A window that has no status has no layout either, so it stores none (#322).

### A picture before the answers (#352)

The questions of the start (is a stop under way, the greeting, the status, the end of [closed tabs](restart-window.md#closed-tabs-stay-closed-291)) used to come before the window had a picture. With a `rustermd` that is slow the app was open for up to 43 s and showed nothing. Now a thread of its own asks them, and the window is there at once.

`main` opens a `StartWindow` (`src/start_window.rs`). It is two apps, one after the other: the page of the wait, and what the answers lead to (the tabs, or one of the pages of [#322](#a-rustermd-that-greets-and-then-does-not-answer-322)). The host sees one app. What it has told the first one, and tells only once (its queue, the size, the appearance, the contrast), the second one hears again.

**What the window shows**

| Time | Picture |
|---|---|
| Up to 0.3 s | The empty window in its colour. A normal start ends here, so no text flickers. |
| After that | "Waiting for your tabs", why there are none yet, that nothing is started or stopped, and "Close window". It says "up to 40 seconds": the 33 s or 43 s of the table above, rounded. |
| When the answers are there | The tabs, or the page that says what is wrong. Nothing has to be clicked. |

**What does not change.** The questions, their order and their limits are the same, and the outcomes too. No tab is started and no layout is stored before the status has come. That is what the page means with "nothing is started or stopped": `rustermd` itself is started in this time when there is none, and after the status the terminals of closed tabs are ended (#291), for 1 s at the most. The thread hands over only what `rustermd` said, and the thread of the window makes the tabs from it. The control socket comes with the tabs too: a `rusterm` command that arrives during the wait finds no window, as before.

**Input during the wait**

- Close window, the close button of macOS and Quit work at once. No answer is waited for. A restart that opened this window [has failed then](restart-window.md). A `rustermd` that the thread has started stays, as after each closed window.
- ⌘, opens the app settings once the tabs are there. Pressed twice, it still opens them once. When another page comes first in the end (one of the pages of #322, or the report of the move from the old app), it does nothing.
- Tab and Enter work on the button of the page. Every other key, and typed text, is dropped. Nobody can see yet which tab would get it, so none of it is kept for a tab. What is pressed once the answers are there, while the tabs are being made, goes to the window with the tabs, as at each start.

**A question that ends with a panic** counts as a `rustermd` that does not answer: nothing is started, and the page offers "Try again". When no thread can be started, the window asks by itself, as it did before.

**A window that cannot start a thread for its tabs** (the readers or the subscription, #355) shows the same page as for a `rustermd` that does not answer, with the error of the system below: it starts no shell beside the ones that run, stores no layout and leaves the file of saved tabs. The log has the cause. The text of the page says "does not answer", which is not exactly it; a text of its own would need a design.

**No late moment.** The wait gives no line in [the record of slow moments](slow-record.md). The thread of the window is free, the window says itself what it waits for, and the reason for a page that follows goes to stderr. The record begins with the window that has the tabs. The turn in which the page gives way to it is in the record all the same, from the moment when the window begins to be made, with the part `open window` (#435).

**A window that nobody sees** (#329) is told so from the start: what macOS says during the wait counts for the window with the tabs.

**Not quicker.** A normal start is a few milliseconds slower, less than one frame at 60 Hz. The aim is only that a silent `rustermd` does not hold the picture back. The answer of a normal `rustermd` is there before the GPU is ready, and the host takes the wakes before it draws, so the first picture has the tabs already: in 80 starts neither the empty picture nor the page was drawn. Medians and 95 % in ms from the start of the program, release builds in turns, 40 starts each, headless at a load of 4 to 6:

| | 1 tab, before | 1 tab, now | 40 tabs, before | 40 tabs, now |
|---|---|---|---|---|
| First picture, with the tabs | 69.8, 77.4 | 74.3, 86.5 | 70.8, 83.0 | 74.0, 89.5 |
| Text of the shown tab | 72.8, 80.3 | 80.9, 92.7 | 75.2, 85.7 | 77.2, 92.1 |

The loading of the program is in these numbers, and differs from start to start by more than this. Without it the first picture comes 3 to 4 ms later on average. A program measured against itself differs by less than 1 ms in each step after the loading.

The design is the artboard "Start: no answer from rustermd yet" on the page "Current: App lifecycle" of the [canvas "Rusterm Design"](https://claude.ai/artifact/1hWafRMdBVZFFcFcoskNNy). It was built first, as the owner decided on 2026-12-22 for all screens (built first, changed after). The picture was shown on 2026-12-25; the owner has not approved it in words.

### What a screen that is late does

| What | Behaviour |
|---|---|
| Selection | Its positions count from the oldest line, not from the top of the view, so a late screen does not move it. A new size and Clear drop the selection and the gesture at once, and again when their screen arrives: the lines are at other places by then, and ⌘C would copy other text. |
| Drag over the edge | The view scrolls later. When the new screen arrives, the selection is extended to the last place of the pointer, without scrolling again. |
| Copy | The text is asked for in the background, and the clipboard is set when it arrives. The copies of all tabs are numbered, and an older one that arrives later does not replace a newer one. The copy buttons (`! <cmd>`, a failed link, the resume notice, Hive) are numbered too. A copy in a text field of the window or in another app is not known here, so a late ⌘C can still replace it. |
| Paste after a copy that is late | The paste first asks whether a copy is late, and only then reads the clipboard. It types the text of that copy, in whatever tab it was pressed, also when that tab is hidden by then. What is typed after it waits behind it. When the copy fails, nothing is typed: the clipboard still has an older text. A copy of nothing leaves the clipboard as it is, and that is typed. Without a text in it that is an empty paste (#301). |
| Paste, `tab send` | The writer reads the screen and the status right before it types, so the paste marks fit the program as it is then. |
| Word, line and link under the pointer | Read from the shown screen, which also holds the rows of a wrapped line outside the view. |
| Mouse reports | Encoded with the mode and the cell of the screen that the user sees. In a tab that was just shown a press, the wheel and a move of the pointer do nothing until its current screen is there: the program that wanted them may have ended, and they would be typed at the prompt. The lines of the wheel do not add up in this time. |
| A key after scrolling | The view goes back to the bottom also when the scrolled screen has not arrived yet. |
| Cursor and key modes | From the newest screen in the window. In a tab without a current screen the writer reads the modes before it sends the key. A program that has just changed a mode gets a key in the old form until its screen arrives, as today between two wakes. |
| `! <cmd>` buttons, `⌘+Click` on a command | The writer reads the screen right before it types, and types nothing when the command is gone from it or when there is no answer. A ⌘+Click compares with the screen of the release. A command that left the screen between the press and the release is typed as it was seen at the press, without its Enter ([terminal input](terminal-input-and-rendering.md)). |
| `⌘+Click` on a link or a file | Does nothing while the old screen of a tab that was just shown is in view. |
| Underline under ⌘ (#117) | Read from the shown screen. None while the old screen of a tab that was just shown is in view. Whether a file exists is asked on a thread of its own. |
| Search | The answer already comes from another thread. The jump to a match becomes a request with a later answer, and an answer for an older query is dropped. |

### How the answer with a screen is read (#314)

An answer of `rustermd` is one line of JSON, an object whose `kind` says what it is. Serde reads such an enum in two steps: first the whole object into a buffer of its own, then the type out of the buffer. For most answers that costs nothing. A screen has one object for each cell, and the buffer made 12,025 allocations for a plain screen of 200x60 where 16 are enough, and took about half of the time of reading.

So the answer to the question for a screen, and only that one, is read straight into its type first. If that does not succeed for whatever reason (an error answer, another kind, a line that is broken or cut), the same line is read as every other answer is, and that result counts. An answer that is not a screen therefore means what it always meant, with the same error text.

- What is sent does not change with this. A `rustermd` that already runs, such as one of 0.8.1, needs nothing new ([the shorter form](#the-shorter-form-of-a-screen-335) came later).
- Both ways to ask do this: the readers of the window, and the queue of a tab that looks before it types.
- Fields that this version does not know are skipped, as before. One difference: what is inside such a field is not looked at any more. Before, a number like `1e999`, half of a surrogate pair or a very deep nesting (128 levels, counted from the start of the line) in there made the whole answer an error. `rustermd` never writes these.

**The size of a screen is checked when it is read**, in one place for all who ask (`Snapshot::checked`). The rest of the app finds a cell by its row and column and relies on this.

- A screen without rows or columns, or whose cells are not `columns * rows`, is refused as a whole. The question fails like one with a broken answer, and the tab keeps its last screen until a good one comes.
- Of any other screen only what does not fit is left out: a link outside the screen, or the place of the cursor. A view further up than the history counts as one at its top.
- Without the place of the cursor the input box of Claude cannot be read, so a text for it waits or is given back, and Enter is not pressed.

`src/daemon_answer_tests.rs` counts the allocations, compares every kind of answer and thousands of broken lines with the reading in two steps, and has the measurement (`measure_the_answer_with_a_screen`, not part of the suite).

### How the answer with a screen gets through the socket (#353)

A screen of 200x60 is an answer of about 900 KB in the form of then, which a window from before [#335](#the-shorter-form-of-a-screen-335) still gets; as runs it is mostly far smaller. macOS gives a Unix socket a send buffer of 8 KB. So `rustermd` wrote 8 KB and slept, the reader woke, took 8 KB and slept, 109 times for one screen, and on a busy Mac each change of thread waits for the processor. The answer was always made completely and written with one call, and no lock of a tab is held while it is written: the rounds came from the buffer alone.

- **`rustermd` asks for a send buffer of 2 MB (`ANSWER_ROOM`) before the first answer of a connection.** Then macOS takes a whole answer at once, up to a screen of about 28,000 cells of plain text or 22,000 full of colours (200x60 has 12,000), and `rustermd` is done with it before the reader begins. A larger answer still goes in a few pieces. Only the buffer of the sender counts: a larger receive buffer in the window changed nothing, so the window cannot correct this for an older `rustermd`.
- **The window reads up to 256 KB at a time (`READ_SIZE`)**, so it takes such an answer with 4 or 5 calls and not with 109. Each connection keeps this memory, and at most four idle ones are kept.
- **When macOS refuses the size**, the connection goes on with 8 KB, as before. It does that when the other end has closed already. A size over the limit of the system (`kern.ipc.maxsockbuf`, 8 MB) is no error: macOS takes the limit.
- **The subscription keeps the 8 KB.** Its messages are small except for the telemetry, and `rustermd` drops a subscriber that does not read for 2 s. With a large buffer it would notice that only tens of thousands of messages later.

**Other large messages.** All answers of `rustermd` on such a connection have the 2 MB, so a long copy, the matches of a search and the status with its layout go in one piece too, up to that size. These stay in pieces of 8 KB, and each is still written with one call:

| Message | Size with 130 tabs (estimated from its fields) | Who waits for it |
|---|---|---|
| The telemetry on the subscription | 20 to 30 KB, at most twice in a second | A wake that comes in the same moment, for 3 or 4 pieces |
| The layout, from the window | 50 to 60 KB | Nobody: it has a thread of its own |
| A large paste, from the window | 4/3 of the text | The later keys of the same tab |
| Answers of the control socket, such as `tab list` | about 85 KB | The program that asked |

The requests of the window keep the small buffer for a reason: the queue of a tab must know whether `rustermd` has a request completely ([keys](#keys-part-2-first-pull-request)), and with a large buffer a long one could be written while nothing of it was read.

What is sent does not change, and the protocol version stays 2. An older window reads the answer in pieces of 8 KB, but does not have to wait for each of them. A window with this change and an older `rustermd` work as before.

**A reader that stops in the middle of an answer.** Before, the thread of its connection slept in the write for up to 15 s and then closed the connection. Now the write of an answer up to 2 MB is done, the thread waits for the next question as on every idle connection, and it ends when the reader closes its end. A larger answer waits as before. Other connections and tabs never waited for it, before or after.

**Memory.** The size is a limit and not an allocation: a connection with nothing on its way costs nothing more. What waits in the kernel is what a reader has not taken yet, and `rustermd` had that in its own memory before. A window has at most 26 questions for a screen on their way (2 readers, 24 queues). If all of them stopped at once, 23 MB would wait for screens of 200x60, and 52 MB is the most. The Mac of the measurement allows 512 MB for all sockets together (`kern.ipc.nmbclusters`).

### The shorter form of a screen (#335)

Today's form repeats the names of the fields in every cell: 888 KB for a plain screen of 200x60, and most of the time of writing and reading it. A screen is asked for after each key and each output, so this is part of the way from a key to its picture. In the second form the cells are **runs**: cells beside each other with the same colours and style are told once, with the characters in one text. Measured with both forms taking turns (200x60, optimized build, median of 1,000): writing and reading plain text took 2.25 ms and takes 0.081 ms, the answer 12 KB; the worst case, another colour in each cell, took 3.33 ms and takes 0.98 ms (numbers in #335).

**Who sends which form.** The window names the forms that it understands in its question: `{"op":"snapshot","id":7,"forms":["runs"]}`.

| | `rustermd` before #335 | `rustermd` with #335 |
|---|---|---|
| Window before #335 | today's form | no name in the question: today's form |
| Window with #335 | ignores the field: today's form | runs |

The protocol version stays 2. A name that `rustermd` does not know means nothing to it, and without a name that it knows it sends today's form, so a later form can be named beside `runs`. The window reads whichever form comes. Since only a new `rustermd` sends runs, a user has them after `rustermd` has started again.

**The form.** A screen of 6x1 with `ab` in red, a wide character, and two blanks:

```json
{"kind":"runs",
 "snapshot":{"size":{"columns":6,"rows":1},"cells":[],"cursor":null,…},
 "cells":{"text":"ab終  ","runs":[[2,2,0,0],[1,0,0,8],[2,0,0,0]]}}
```

- `snapshot` is the screen as in today's form, with `cells` empty and without `above` and `below`. A field that the screen gets later comes along by itself.
- `cells`, and `above` and `below` when there are rows outside the view, each are `{"text":…,"runs":[…],"marks":[…]}`.
- A run is `[count, foreground, background, style]`.
  - A colour is `0` for the default, `1 + n` for entry `n` of the palette, and `16777216 + 0xRRGGBB` for a colour given in full.
  - The style is the bits of the flags of a cell (0 to 255), plus `256` for a run of blanks, which are not in `text`, or `512` for wide characters that stand alone.
  - A run whose style has `WIDE` (8) and neither of the two counts **characters**, and each stands for two cells: the character, and a second cell `'\0'` with the same colours and the flags without `WIDE`. That is what the terminal makes, so Chinese text is one run.
- `marks` is `[[place, text]]` for the cells that have combining marks or variation selectors; the place is the number of the cell from 0. It is left out when there are none.
- Blanks at the end of a row are not special. `rustermd` writes 16 blanks or more of one style as a run of their own (style `256`, nothing in the text), and fewer in the text, as the two in the example. The window reads a run of blanks of any length from 1.

**Reading it.** An answer whose line begins `{"kind":"runs"` is read straight into its type, any other as before, so an old `rustermd` costs no second reading. The cells are made again and the screen goes through the same check as today (`Snapshot::checked`). With runs a very short line can name a very large screen, so the sizes are checked **before a cell is made**:

- `columns` and `rows` are 1 to 1000, the most that the terminal makes;
- the runs of the screen give exactly `columns * rows` cells. They are added up with checked arithmetic and the adding stops at the first run that goes over, so no count can overflow the sum;
- `above` and `below` are whole rows, at most 128 each (the terminal sends at most 65).

A line that breaks one of these, has too few or too many characters for its runs, a colour or a style that does not exist, a run of no cells, or a mark outside its cells is an error of that question, never another screen: the tab keeps its last one.

The form is in `src/daemon_runs.rs`. `src/daemon_runs_tests.rs` has the fixed lines, the four combinations, a screen with something in every field, random screens that go there and back, broken and damaged answers, and the measurement (`measure_the_runs_of_a_screen`). `measure_the_way_of_a_screen` in `src/daemon_socket_tests.rs` times a real question in both forms. A change of what the form means needs a new name in the question.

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
- A write of a message for an agent ([message-and-draft.md](message-and-draft.md)) is not repeated either way: it was typed because of a look, and that look is old by then. The sender hears that nobody knows.
- When it is not known whether it arrived, the write is not repeated and counts as failed. A key that is missing can be typed again; a command that ran twice cannot be taken back.
- After a write that failed, the input that waits behind it is dropped, whatever the reason was. Otherwise a command that lost a part would run with the Enter behind it. Sizes, scrolling and Clear stay. The same holds when the connection ends during a scroll, a size or a Clear.
- The questions for the screen and the status before a paste change nothing, so they are asked once more on a new connection.

**Input that is lost is written to the log**, one line for each loss, with the tab and about how many bytes, and never with the text: it can be a password. The same is said once when a tab starts to refuse input.

**The start of a shell** is asked for once too, or a second shell would run without a tab. When the connection ends before the answer, the shell is looked up in `rustermd`, and only when it is not there the request is sent once more. The id of the tab does not name the shell: more than one terminal can have been started with it, and another tab can show one of them (#291). So each request has a mark of its own (`asked`), and the request `started_by` says which terminal it started. A `rustermd` from before the mark does not know the question: there the shell is taken by the id of its tab, and never one that a tab of its layout has. When there is no answer in time, it is not sent again: the caller hears of an error, or goes on waiting when it is not the thread of the window. The list is asked once and may take 2 s, and the question which terminal was started 2 s more. When that question gets no answer, no terminal is taken and the request is not sent again. In `src/sessions.rs` the start has three steps: `asker` and `attach_spawned` belong to the thread of the window, and what is between them, [which reads the disk](#what-the-start-reads-from-the-disk-298) and asks `rustermd`, to any thread.

A tab that has no shell yet and is shown, or starts with the window, takes these steps on three threads (#217); so does a new tab by mouse or key (see [new tabs](#new-tabs-by-mouse-or-key-part-b2)): the window gathers what it knows without the disk, a thread `tab-start` reads the rest and waits for `rustermd`, and the window attaches the answer to the tab with this tab id. It gives up only when the window ends. See [restart-window.md](restart-window.md).

Two rare cases are left:

- After the time limit of 10 s the list is asked once. A shell that `rustermd` starts later than that runs without a tab until the next window attaches it. When the tab was closed and opened again, or started again, meanwhile, there are two shells with one tab id, and the next window can take the late, unused one. So a caller that waits on a thread of its own does not give up while the window runs.
- With a `rustermd` from before the mark only: a terminal with the tab id that no tab of its layout has can still be taken, for example the old one of a tab that was closed and opened again, or one that a tab got so lately that the layout does not have it yet.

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

- ⌘V takes the text of the clipboard as it is when it is pressed. A ⌘C that is on its way counts as it does in a running tab. Without a text nothing is kept, also when there is a picture ([why](terminal-input-and-rendering.md#v-with-a-picture-livepaste)).
- A composition of an input method is not drawn while the tab starts, only its result is kept, in its place between the keys. A composition goes on when the shell arrives: the terminal is shown, the input field of the start stays, unseen, until the terminal takes its first key, and the committed text goes into the shell once. The keyboard moves to the terminal when the composition has ended. A composition also goes on when another starting tab is shown, and its text goes to the tab that is shown then, as keys do. With a running tab shown it ends, as between two running tabs. Surface tells the app since v0.21.0 when a composition has ended, but this field does not use it yet; until the first key a screen reader finds two fields named `Terminal input`.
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

## The conversation of a tab (#298)

A tab can wait for a conversation ([rename.md](rename.md), 4.6). When a Claude shows another one in it, only the transcripts say whether the one that the tab waits for went on there. The window read them itself, so a slow disk stopped it, at each wake for as long as the profile was not signed in. Now a thread reads them (`conversations`, `src/resume_look.rs`):

- **One question for each new conversation in a tab**, and not one for each wake. It names the conversations that the tab holds and asks where each of them went on. There is no question when none is needed: the tab waits for nothing, or the conversation is its own. A tab that has none of its own needs none either when the conversation is the one it waits for, or the process was told to resume that one.
- **The tab keeps its ids until the answer is there.** Then they, the name and the notice change in one step, by the same rules as before. The state, the title and the progress of the tab do not wait. The thread that draws reads no transcript.
- **What happens meanwhile waits in a queue of the tab, in the order in which it was seen**: another conversation, the end of the Claude or of the shell, a sign-in that was found, and the answer of a resume. The first one is decided first, also when a later answer comes earlier. So a tab ends up with the same ids as with a quick disk.
- **The queue has a limit.** It holds at most 32 changes, and each waits at most 60 s. While one waits, a timer wakes the window every 5 s to look at that, so it also holds for a hidden window in which nothing else happens, and a change can wait 5 s longer. Then the first one is decided without the disk, and the log says so. A look that fails, or whose thread ends, counts as "it went on nowhere". This can keep a conversation that is no longer needed, and in one case it forgets one; [restart-window.md](restart-window.md#when-the-disk-does-not-answer-before-a-stop-298) names it.
- **A tab that is closed** takes its queue along. The answer is applied in the list of closed tabs, and also after ⌘⇧T brought the tab back with its shell. A tab that gets a *new* shell has to know at once what to resume, so it is decided without the disk then.
- **Another tab** gives up a conversation only when this one has it, so not before the answer. A tab whose own changes wait gives up nothing.
- **A quit or a restart that leaves the tabs running** saves the ids as they are, and the next window sees the conversation again. It waits for the disk in the same second in which `rustermd` gets the last words, not one second more. How "Stop all" waits is in [restart-window.md](restart-window.md#when-the-disk-does-not-answer-before-a-stop-298).

Limits:

- **One read that never returns stops the questions of all tabs**, because there is one thread. From then on each change that needs the disk waits its 60 s and is decided without it, until the window starts again. Before, such a read stopped the whole window.
- **The delay can be seen.** While the disk is late, the tab keeps the name and the notice that it had, and `tab status` already gives the new conversation in place of the old one, whose id it leaves out until the tab is decided. With a quick disk nobody notices.

### Which Claude Code is the tab's (#558)

The conversation of a tab is that of the Claude Code that is the program of the tab, not of an interactive `claude` (or `claude attach`) that another agent started inside it: another Claude Code (interactive, `-p`, or a background job), `agy`, or Codex (including under `node`).

- **One decision point.** `detect_if` in `src/claude_session.rs` filters candidates with `classify_inner` (including the process currently running under the shell PID itself, so `exec claude`, `exec agy`, `exec codex`, and `exec claude attach` are handled), so every caller gets the same answer: the window scanner, saving outside the window (`save_ids_keeping`), `for_process_tree_in` (Inspector context and Auto-Ask), `pid_of_session`, and the one-conversation-per-tab check. As a safeguard, `resolved_claude` in `src/lib.rs` also leaves the tab's conversation and name unchanged if it ever receives `inner: true`.
- **Outer Claude Code stays visible.** While an inner `claude` runs under an outer Claude Code (or `claude attach`), `detect_if` skips the inner one and finds the outer one with its own id and name. A `/rename` of the outer Claude Code counts at once (see [pane-names.md](pane-names.md)).
- **`agy` and Codex tabs.** An inner `claude` is none of the tab (`Detection::Gone` when no outer Claude, helper, or unreadable file is present). Saved ids (`claude_session_id`, waiting ids, and `other_agent`) stay as they are, and the inner `claude` alone does not put the tab in the missing-conversations list before a stop.
- **Unknown ancestry.** `classify_inner` inspects all ancestors up to the shell. If any ancestor is surely an agent (even when another process in between cannot be read), the candidate is treated as inner and skipped. If all ancestors are read with no agent, its conversation and name count. Otherwise ancestry is unknown (with transient failures such as empty arguments on a `claude` ancestor taking precedence over persistent failures, and a path that does not reach the shell staying persistent). In the window, outside saving, context, and Auto-Ask, unknown ancestry returns `Detection::Unknown` so conversation, name, and name owner stay unchanged. The scanner remembers only unknown ancestry: persistent failures at once, and transient failures after one early retry until a process, session file, or transcript output changes; every other `NotNow` (such as a missing transcript, an unclear move, an unreadable file, or a process that changed mid-pass) is retried on every pass. In the one-shot move from the old app (`save_ids_at_keeping_names`), there is no second try after stopping the old app, so unknown ancestry takes the found conversation while keeping the tab name and name owner unchanged (as for an inner `claude`).
- **Unchanged cases.** A `claude` started directly in a shell tab (or by a script or `Makefile`), a second `claude` after the first ended or was stopped with Ctrl+Z, `/resume`, `/clear`, `claude attach` directly under the shell, background jobs, and `claude -p` work as before.
- **Already-saved inner ids.** A tab that already has an inner conversation id in `workspaces.json` cannot be told apart from the file alone, so nothing is guessed or deleted. When the tab's own Claude Code is seen again, its id comes back by the existing rules.

## Control commands (part 3)

A command has up to three steps. The window thread finds the tab and checks the rights, a worker asks `rustermd` or runs git, and the window thread applies the result. Commands that need no worker (`tab list`, `tab status` and the like) answer from the mirror at once, with no request. `workspace list` and the other commands that answer with a workspace need a worker for one thing, the kind of its folder.

- Answers and errors keep their text.
- Commands of one connection stay in order, because its thread waits for each answer. Text for one tab is ordered by its queue.
- The third step looks the workspace and the tab up again by their ids, as they may have moved or closed in the meantime.
- **A caller that gave up**, after 15 s or because it ended: a command that has not begun is not carried out, and text that still waits in the queue is not typed. What has begun is finished. The error after 15 s says which of the two it is: "nothing was done" (for a text "nothing was typed") or "it may still be carried out". A caller has to keep its connection open until the answer: a request whose caller has gone when the server reads it never reaches the window. For this first look a caller that has closed only its writing side is not gone. While its request waits for the window it counts as gone, so such a command is carried out only when the window takes it at once (#354). The thread of the connection writes this error, so it comes also while the window thread is busy. `rusterm` waits 60 s for it and an MCP tool 45 s, and a script can tell "nothing was done" from "not known": [control-plane.md](control-plane.md#carried-out-not-carried-out-not-known).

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
| The caller closed its connection | Everything is finished and the tab stays. A command that had not begun is not carried out |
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
| the transcripts of the conversations of a tab, to see [where they went on](#the-conversation-of-a-tab-298) | a tab that waits for a conversation shows another one | a thread, once for each new conversation | #298 |
| `shutdown` | Stop all | worker | 4 |
| `hello`, `status` | start of the window | [the thread of the start](#a-picture-before-the-answers-352) | #352 |
| `close_session` for tabs that were closed before the last window ended | start of the window | [the thread of the start](#a-picture-before-the-answers-352), before there are tabs, for 1 s at the most | #291 |
| the first `save_layout` | start of the window | the thread for the layout, [as each later one](#the-first-layout-352) | #352 |
| `subscribe`, with the `hello` before it | start of the window, a subscription that broke | the thread of the subscription | #322 |
| `spawn_session` for the shown saved tab and the pinned ones | once the status is there | worker, [as for a saved tab that is shown](restart-window.md#resume-a-tab-when-it-is-first-shown-217) | #217 |

## The layout and the Auto-Ask switches

`rustermd` keeps the layout of the tabs for the next window. The window sends all of it with each change of tab and each change of the status of an agent, so with many agents this is the most frequent request. Each of the two has a place for one value that waits. A newer value takes the place of the one before, and the next is sent only after the answer for the last one, however long that takes. So an older value never replaces a newer one.

A layout that is the same as the last one is not sent again. The last one counts only while it is sure that `rustermd` has it: when it could not be sent, the same layout is sent once more, with the next change of the window or at its end.

**Only the `rustermd` that has the tabs of the window gets its layout.** After a stop another one can run at the same socket, with the tabs of another window, and their numbers start again from 0. A layout of the old window there would take the place of the newer one: closed tabs would come back, names and pins would get lost, and a tab could be shown with the shell of another. So a window that knows that its `rustermd` has ended sends no layout any more, also not at its end. It hears of that from `rustermd` itself, or within about a second from the greeting. For the time before, each connection is asked once, with the greeting, which process it belongs to, and the layout is sent only on one that belongs to the right process. A connection stays with its process, so nothing can change between the question and the layout.

The same is true for the Auto-Ask switches and those of the telemetry panel: they name the tabs by number too, and Auto-Ask types into a tab. An old window must not turn it on in a tab of the new one. A switch of the telemetry panel that is not sent for this reason counts as answered, so the panel goes on with the news of `rustermd`.

Two windows on the same `rustermd` still share one place for the layout, and the last one that is sent counts.

The switches also name the tabs that were closed with ⌘W and whose shell still runs, as off: nobody sees such a tab, so nothing may be typed into it. Without that, "off" for a tab that is closed right after it could be skipped, because the newest value no longer had the tab. A tab that is opened again gets its own switch back.

`rustermd` has the layout only in memory. A stop of `rustermd` therefore waits for no layout: the tabs come back from `workspaces.json`, which has a writer of its own.

### Only the `rustermd` with the tabs gets a request of a tab (#378)

The same holds for every request that changes a tab which it names by its number, and for the start of a shell, which gets a number: keys, pastes and messages, sizes and scrolling, the end of a tab. It holds for the text that a user or an agent takes too: copy, `tab read` and a search. The connection that the window has for its tabs sends such a request only on a connection whose greeting names the process of the window, so nothing can reach the other one, also before the window has noticed that it is another one. To the window it is as with a `rustermd` that is gone: what waits to be typed is dropped, a read of text finds nothing, a new tab says that its shell did not start, and the log has a line. A tab that is closed leaves the window; its program ended with the `rustermd` that ran it.

The reads of screen and state that keep the window current are not checked: before the window has noticed the change, it can show the screen of the tab of the other one. The status that names the shells for the Claude conversations is used only when it comes from that process. A window at its start ends the [closed tabs](restart-window.md#closed-tabs-stay-closed-291) only of the process that named them. The protocol is the same, so this works with a `rustermd` of an earlier version.

A request that names no tab is not checked: `shutdown` ("Stop all") goes to whichever `rustermd` listens. The `rusterm` command and the MCP tools ask the window for a tab, not `rustermd`.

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

Closing the window does not stop `rustermd`. The input in the queues, the last layout and the end of tabs that were just closed are still sent, for at most one second in all. After that the window ends and the rest is lost; the last keys before a quit then get lost only when `rustermd` is late by more than that. The readers hold nothing that has to be saved. In the same second the window takes the answers about [the conversations of its tabs](#the-conversation-of-a-tab-298).

**What the end itself changes is sent before the wait (#341).** A quit takes the newest reports of the hidden tabs, which no wake has brought yet, and the layout has their titles. An effect sends the layout, and effects run only after the whole press of a button. So the quit sends the layout itself, and waits then.

The order is: what was typed and the end of the closed tabs; then the answers of the disk, for which the window waits until 0.9 s are over; then all that the quit changes in its own state; then the layout with all of it, which has the rest of the second. When `rustermd` or the disk needs the whole time, the layout is sent and not waited for.

**What changes after the wait has the rest of the same second.** A restart of the window ends it in the middle of a wake, and what else came with this wake (a status, a folder, a control command) is applied after the wait. So the window waits a second time when it goes, but only until the second is over that began with the first wait. The two together never take longer than one. A quit that is called off starts no second, and each end that comes has a full one.

Not in the last layout: news of a tab that is still on its way to the window when the button is pressed. The next window reads the folder, the status and the end of each tab from `rustermd`, and looks for the Claude conversations again.

## Tests

A stand-in passes each request on to a real `rustermd` in the test, and the test sets how long each kind of request is held. No test makes real load.

- Every request takes 2 s: a control question, a key and showing another tab each take less than 100 ms, and the window thread made no request.
- Many changes during one fetch: one more fetch, and the last screen is shown.
- Keys, pastes, a control command, a size and scrolling in one queue arrive in order.
- The connection ends before, during and after a write: each byte arrives once.
- A tab is closed while a write waits: the rest is not written, and nothing hangs. The same for a tab that is closed with ⌘W and opened again.
- A write of which nobody knows whether it arrived: what waits behind it is not typed.
- The layout is held: a change of tab does not wait, and the last layout arrives, also at a quit, and also when it changes after the quit has waited. Both waits together take one second. A layout that did not arrive is sent again. Another `rustermd` at the same socket keeps its own layout and Auto-Ask switches, also when the window has not noticed it yet (`tests/window_waits.rs`), and the switches of the telemetry panel (`tests/small_waits.rs`). It gets no request of a tab either (`src/other_rustermd_tests.rs`, `tests/window_waits.rs`). The end of the waits is checked with a clock of the test (`src/layouts.rs`).
- The wheel and the pointer on the old screen of a program that ended type nothing.
- Output and a new size together: the last screen has the new size and the last output.
- The resume guard does not type when a key came first, from this window or from another client.
- A paste, a send and a button on a screen that is late or was never read; a copy in one tab and a paste in another; a subscription that broke (`tests/window_late.rs`).
- Control commands with late answers: `tab read`, `ws discover` and `tab send` do not stop the window, a text is "sent" only when it is written, and what a caller gave up is not carried out later (`tests/control_waits.rs`).
- A disk that is late for the conversation of a tab: the window reads nothing itself, each new conversation is asked about once, and many changes with answers in any order give the same ids as a quick disk. Also a tab that is closed and reopened, a stop and a quit meanwhile (`src/resume_look_tests.rs`, `tests/resume_look.rs`).
- Commands that start a shell, with a `rustermd` and a git that take 2 s: the window goes on, and each row of the table above (`tests/control_starts.rs`). The tab picker: `tests/quick_tabs.rs`. A hook that sleeps, one that leaves a program behind, and two worktrees with one name at once (`tests/worktree_guards.rs`).
- The telemetry switches, removing a profile, and the two looks at the disk (`tests/small_waits.rs`).
- New tabs by mouse or key with a `rustermd` that takes 2 s: each action is answered in less than 100 ms, the window thread makes no request, and what is typed right after it arrives in the new tab in order; and each row of the table above (`tests/new_tabs.rs`).
- The disk is late when a tab starts, with a stand-in for the choice of the shell that waits: the window goes on for a new tab and for each command, the choice is never made on the thread of the window, a tab that was closed does not come back, and an error shows where it did (`tests/start_disk.rs`).
- Find, Next and Clear with late answers; an answer for an older query is dropped.
- Nobody sees the window: a tab that prints all the time gets about one screen in a second, its state arrives at once, and the newest screen is there right after the window is seen again (`src/window_transport.rs`, `tests/seen.rs`).
- A stand-in that takes a subscription and never answers, that answers in pieces, late, or together with the first news, and that ends each subscription (`src/subscription_tests.rs`). A window whose subscription is not answered shows its tabs, and later what they printed meanwhile (`tests/subscription_late.rs`).
- A `rustermd` that greets the window and then does not answer, or is stopped: nothing is started, no layout is stored, and the next start has the tabs (`tests/start_silent.rs`).
- A window whose thread for the readers or the subscription cannot be started: the same, and the threads that did start end (`src/start_threads_tests.rs`).
- `rustermd` does not look for connections while nobody connects, never looks in vain, waits after an error that stays, and a stop ends the loop without the socket file and leaves another `rustermd` at that path alone (`src/daemon_accept_tests.rs`, `tests/daemon_stop.rs`).
- The first layout is held: the first picture and the text of the shown tab come at once, a new tab starts, and the layout arrives later, also after a connection that ended and at a quit right after the first picture. The window thread asks nothing after the status (`tests/start_held_layout.rs`).
- The greeting and the status are held, one after the other: the first picture is there within 1 s, it has no text at first and then the page of the wait, and a late answer brings the tabs without a click. No key of the wait reaches a tab, ⌘, opens the settings once, closing works at once, and the thread of the window asks nothing at all. Closed tabs that end late show the page too, and hold nothing (`tests/start_picture.rs`). A restart whose window is closed before it had its tabs has failed (`tests/start_restart.rs`).
- A screen is in the socket completely before anything of it is read, the window takes it in a few reads, readers that stop or leave hold nobody, a screen larger than the buffer arrives complete, and a subscriber that does not read is dropped (`src/daemon_socket_tests.rs`, which also has the measurement `measure_the_way_of_a_screen`).
- The lock of the readers is held: a build that shows and hides no tab does not wait. A tab without news wakes no reader when it is shown. After a broken subscription, and after it was attached again, the shown tab gets its screens (`src/window_transport.rs`).
- The wakes are held for 100 ms and for 1 s: commands are done once and in their order, a program that ended is shown as ended, a quit does not wait, and a key right after a change of tab goes to the new tab (`tests/held_redraws.rs`).
- An equal answer, and a report of a hidden tab that the window does not show, give no frame; the newest one is there when the tab is shown, after 5 s and at a quit (`tests/window_redraws.rs`, `src/window_transport.rs`).

## What the window costs with many tabs (#432)

Measured in an optimized build, without a window: 30 tabs in 8 workspaces, 16 of them with a program that reports, on a laptop window (1440x900 at scale 2, screen 143x41) and on a large one (2560x2880 at scale 1, screen 287x158). `tests/wake_cost.rs` has it:

```text
cargo test --release --test wake_cost -- --ignored --nocapture --test-threads=1 what_the_window_costs
```

Each thing is done 100 times, with a picture drawn to a texture for up to 40 of them. The table of the run is on the issue. What it showed:

- **The work of the window itself stays far below one frame of 16 ms.** What runs before the view, the view, the comparison with the view before and the layout are each about 1 ms or less in the median. A picture, which is the part of Surface, takes up to about 3 ms of the thread on the laptop window and about 6 ms on the large one.
- **What took longer than a frame was the wait for a screen** of the large size: about 16 to 20 ms in the median for a change of tab, a change of workspace and a key. With the shorter form of a screen (#335) it was 3 to 7 ms.
- So nothing in the window was changed for this.
- `rustermd` tells a status at most once in 100 ms. The measurement leaves that much time between two changes: a change that is taken back within it wakes nobody.

## First-start workspace name repair (#561)

On startup, both paths (`Rusterm::reattach_from_daemon` when `rustermd` already holds live sessions, and `Rusterm::restored` / `first_start` otherwise) finish building the full window state first. Before `sort_out_saved_tabs` and `start_shown` launch any shell, the window calls `unique_names::apply_first_start_repair` so duplicate or colon workspace names across all profiles are repaired once with a backup copy and `names-changed.json` (mode `0600`). See [pane-names.md](pane-names.md#first-start-repair-and-names-changedjson) for the crash-recovery steps and file format.
