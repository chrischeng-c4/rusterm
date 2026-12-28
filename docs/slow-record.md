# The record of slow moments

Rusterm writes one line when the window, a key or a picture was late (#296). It is always on, because a stall that comes now and then cannot be caught from outside: a request over the control socket sees only the window's thread, and a sample sees only its own few seconds.

## Where it is and how to read it

`slow.jsonl` in the data folder of the channel, next to `workspaces.json` (`~/Library/Application Support/rusterm/` or `rusterm-preview/`). One JSON object in each line, the newest last. At 256 KB the file becomes `slow.1.jsonl`, which replaces the one before it, so the two never take more than 512 KB. Only the user can read them. Both can be deleted at any time. Beside them `turns.jsonl` [counts the turns](#what-made-the-thread-work-turnsjsonl).

```sh
tail -f ~/Library/Application\ Support/rusterm/slow.jsonl
```

```json
{"at":"2026-12-24T16:20:57.123+08:00","stage":"turn","ms":312,"cpu":295,"load":74.2,"parts":{"control tab.list":250,"view":40},"rest":22}
{"at":"2026-12-24T16:20:58.004+08:00","stage":"key to rustermd","ms":420,"load":74.2,"tab":12,"before":3,"queue":0,"rustermd":417}
{"at":"2026-12-24T16:20:58.301+08:00","stage":"key to picture","ms":717,"load":74.2,"tab":12,"before":3,"queue":0,"rustermd":417,"program":20,"reader":260,"window":17}
{"at":"2026-12-24T16:21:10.950+08:00","stage":"tab to picture","ms":180,"load":70.9,"tab":7,"reader":165,"window":15}
```

`at` is when the late thing ended, `ms` how long it took, and the other times are parts of `ms`. `load` is the load of the last minute when the line was written. `tab` is the number that `rusterm tab list` shows. `lost` is there when lines before this one were dropped, or keys that were to be looked at, and says how many.

**`turn`**: the window's thread was busy, from the moment when macOS woke it until it waited again. Nothing else happens in the window meanwhile. `cpu` is how long the thread really ran in that time. Near `ms`, it had much to do, and `parts` says what. Far below `ms`, it did not run: it waited for a lock, a file or another program, or macOS gave the processor to others. Then a part with much time is only where the thread stood, not what is slow. `parts` has up to four names with the most time, each without the parts inside it, and in the same time as `ms`:

| Name | What it is |
| --- | --- |
| `control <method>` | A command over the control socket. A method that Rusterm does not know is `control other`. |
| `tab news` | Output, a report or another state of a tab. |
| `open window` | The making of the window once `rustermd` has answered at a start: the tabs are attached and the pinned ones started. The record begins inside, so the turn is measured from before (#435). The view and the first drawing that follow in the same turn are apart from it. |
| `answer`, `start of a tab`, `back from a thread` | Results of work that ran on another thread. |
| `metrics`, `telemetry`, `hive`, `pull request` | News of these parts of the window. |
| `save`, `layout for rustermd` | The look whether something has to be kept. The writing is on other threads. |
| `key` | What a key or a typed text does in the terminal. |
| `view` | The build of the view. |
| `lock` | The wait for a lock that another thread held. Only the locks between the window, the readers and the queue of a tab, and that of this record, have it. A wait for any other lock is in the part around it, or in `rest`. |
| `rest` | Everything else: layout, drawing and handing over the frame in Surface, macOS itself, and what has no name here yet. |

**`key to rustermd`**: from a key to the answer of `rustermd` that its bytes are written. `before` is the time from the key press, as macOS stamped it, until the terminal got the key. More than 10 s is not believed and counts as 0: AppKit can still hand out an old event. `queue` is the wait for what was typed before, `rustermd` the time until the thread of the queue heard the answer.

**`key to picture`**: from a key to the first build of the view with another screen, asked for after everything before the key was done. `program` is the time until the program printed something, `reader` until the new screen was read from `rustermd`, `window` until the view was built with it. When the picture was there before the answer was heard, the picture counts, and `rustermd` ends when the program printed. A key that `rustermd` took late has both lines, unless the program printed something else meanwhile. A large `program` means that the time passed in the program in the tab and not in Rusterm; [what the program did](#what-the-program-did-was) says more.

### What the program did: `was`

`program` alone does not say whether the program worked, waited or had not even read the key (#478). So when nothing has come of a key 100 ms after the terminal got it, and `rustermd` has written it, the thread that writes the record looks at the program once, and once more when the line is written:

```json
{"at":"…","stage":"key to picture","ms":1019,"load":9.1,"tab":0,"echo":false,"was":"idle","looked":906,"ran":2,"waited":0,"before":0,"queue":0,"rustermd":0,"program":1016,"reader":1,"window":1}
```

| `was` | What it says |
| --- | --- |
| `not read` | Input still waited in the terminal at the first look: the program had not read it. |
| `ran` | It used the processor. |
| `waited` | It was in the line for a processor longer than it was on one: the Mac was busy, or macOS held it back. |
| `idle` | It ran and waited for less than a quarter of the time: it waited for something else, such as the network, the disk, a timer or a program that is not in its job, or the key made it print nothing until later. |

`looked` is the time between the two looks, `ran` the processor time of the job in it and `waited` the time that the job was ready to run and did not. These three are not parts of `ms`. The job is the program of the tab and the process group in the front of its terminal, so several programs and threads count together and `ran` can be more than `looked`.

`echo` is `false` for a key press that is not a text, such as Enter, Esc or an arrow. A program need not print anything for it, so its `program` time can be long for no fault of anybody.

What can be done: with `waited`, fewer builds at the same time, or `nice` for the builds. With `not read`, `ran` or `idle`, the time was not spent in Rusterm; a report to the maker of the program can give these numbers. They are a hint and no proof, because of the limits below: a program that starts many short ones, such as a build, shows as `idle`, and typing that goes on shows as `not read`.

A line has no `was` when the program printed within 100 ms, when `rustermd` had not written the key by then, when the line was due less than 50 ms after the first look (a key that is hardly late), or when macOS does not say: the job has a program of another user, as with `sudo`, has more than 256 processes, or has one at the second look that was there before the first and not in the job then, as a job that `fg` brought to the front.

The limits:

- The first 100 ms are not looked at.
- The second look is when the line is written, so it includes the `reader` and `window` time of the line. When those are large, `was` speaks of a time in which the program had printed.
- What a program used that began and ended between the two looks, or ended before the second, is not known. A compiler that is started for each file is such a program.
- `waited` of a program that macOS holds back is tested only on a Mac with two kinds of processors.
- `not read` also counts input that was typed after the key. A program that had read the key and was too busy to read the next one shows the same. In the mode in which a terminal hands over whole lines, a line without Enter does not count as waiting.

### Scheduling of a program in a tab

`rustermd` sets nothing on the scheduling of the programs that it starts. A program in a tab has the values that a shell gets anywhere: nice 0, priority 31, no task role and no clamp (measured 2026-12-28 in a tab, macOS 27, M1 Max; not side by side with a program in Terminal.app). A build that is not started with `nice` has the same priority, and `nice -n 10` gives priority 21. macOS lowers the priority of threads that use much processor time, so that those that wait for input run soon ([Kernel Programming Guide](https://developer.apple.com/library/archive/documentation/Darwin/Conceptual/KernelProgramming/scheduler/scheduler.html)). The window has priority 47 as the app in front, which is not passed on to its programs.

**`tab to picture`**: from the change to a tab until the view was built with its current screen. A tab that resumes a conversation which was written less than 60 s before waits about 2 s first, on purpose (`WATCH` in `src/resume_guard.rs`), and that shows here as 2.2 to 2.6 s, nearly all under `window`: it is no stall.

A stage for the frame itself, with `gpu` and `drawable`, follows with the hook of chrischeng-c4/surface#614.

## What made the thread work: `turns.jsonl`

Turns that were in time are not lines of the record, but many of them are what the window's thread costs (#467). Each turn is added up, and after five minutes one line goes to `turns.jsonl`, beside `slow.jsonl`. At 1 MB it becomes `turns.1.jsonl`, so the two never take more than 2 MB. 12 lines are written in an hour of use. With lines of 1 KB the two hold more than three days of a Mac that never sleeps; a line with many sets of causes is longer. Unlike the record it goes on while nobody sees the window.

```json
{"at":"…","s":300,"thread":1562.4,"load":6.1,"unseen":0,"values":{"hidden tab":200,"shown tab":600,"pointer move":90},"turns":{"shown tab":[590,590,1006.5],"pointer move":[88,3,11.2],"none":[52,9,20.1]}}
```

| Name | What it is |
| --- | --- |
| `s` | The seconds that the line covers. A time while the Mac slept does not count. |
| `thread` | The processor time of the window's thread in them, in ms. What it has over the sum of the turns ran between turns. In the first line it begins with the making of the window. |
| `values` | How often something of each cause came. Several can share a turn. |
| `turns` | The turns by all the causes that they had, as `hidden tab + system metrics`, each with three numbers: how many, how many of them built the view, and the processor time of the thread in them in ms, the drawing included. |
| `unseen` | The turns at whose end nobody could see the window. |

The causes:

| From | Causes |
| --- | --- |
| What reaches the window from another thread | `shown tab`, `hidden tab`, `closed tab`, `system metrics`, `elapsed time`, `changed files`, `transcripts`, `pull request`, `control command` (also work that comes back), `answer`, `telemetry`, `hive`, `context`, `telemetry history`, `start facts`, `notice`, `sign in`, `update`, `rush version`, `resume`, `stop check`, `profile` |
| The events of macOS | `pointer move` (also a drag), `click`, `wheel` (also the gestures of a trackpad), `key`, `key up`, `shortcut` (a key with ⌘), `paste` (⌘V), `modifier key`, `system event` (all others) |
| A part of the turn | `key` (what was typed into the terminal, also by an input method), `start of a tab`, `open window` |

A turn in `none` had no event and nothing from another thread. That is what Surface and Weave do by themselves: a blink of the caret, a redraw that Surface put off and gave later, and animations. Surface does not tell why it draws, so these cannot be told apart. A line is written at the end of a turn, so a window with no turns writes none, and what was not written when the window ends is not kept.

## What it cannot say

- Whether the picture reached the screen. Both `picture` stages end when the view is built. What Surface does after that, and a GPU or a display that is late, needs a hook there (chrischeng-c4/surface#614). A window that stands still without any line here points to that.
- What an action outside the terminal does, such as a click on a tab or a shortcut, has no name of its own yet. It is in `rest`, apart from the parts inside it.
- For a key, the picture is the first new screen after it. A program that prints all the time gives one at once, whether or not it is the echo.
- A key after which the program prints nothing for 2 s has no `key to picture` line. That is a password, or a program that ignores the key. Output that does not change the screen does not count. When the tab is scrolled or gets another size before the program has printed, the key is dropped, because the next screen says nothing about it.
- While one key of a tab is measured, the next ones are not. The wheel, the pointer and pasted text are not measured.
- Keys and tabs are measured only in tabs of `rustermd`, which is what the app uses. A key into a tab whose screen is not current yet is not measured, and neither is one that the tab does not take.
- A time while the Mac slept does not count: the clock stands still. Nothing is written for a moment in which nobody could see the window: hidden, minimized, fully covered, on another Space, with the screen locked or the display asleep. macOS slows such an app down. Measurements that were open then are dropped, and so is what began in the first 2 s after the screen was unlocked.

## What is never in it

Only numbers, `false` and names from a fixed list in the code. No text or title of a tab, no key, no path, no conversation id, no name of a workspace. The type of a line has no place for a text that is made at run time.

## How it works

`src/slow_record.rs` has all of it, apart from the sums of the count in `src/turn_count.rs` and the looks at a program in `src/key_look.rs`. The limit is 100 ms for each stage.

- **A turn** is measured by an observer of the run loop (`CFRunLoopObserver`), so it also covers what Surface and macOS do, without a hook in them. It starts after the wait and ends before the next one, behind the observer of winit, which draws there. winit registers its own observer when the event loop is made, before the window, and equal ones run in the order in which they were registered. The end of one run of the loop is not the end of a turn: AppKit handles an event after it. A dialog of macOS runs a loop inside the turn. Each of its turns counts for itself, and what began before it counts only from there.
- **Parts** are guards on the stack (`part("view")`). On a thread without a turn they do nothing. The lock of the readers is tried first, so a free one costs nothing more.
- **Keys and tabs** have one small record in the mirror of each tab. The window, the queue and the reader each write their time into it. A key is found again by counting: the queue carries out its changes in order, so the key is done when as many changes are done as were put in up to it.
- **A late key** costs the looks only when it is late. Each measured key is told to the writing thread with one message; 100 ms later that thread sees whether something came, and only if not it asks macOS: the process group of the terminal, the unread input (`FIONREAD` on the tty, opened a second time) and `proc_pid_rusage` of each program of the job. Nothing of it goes through `rustermd`, so an older one serves as well, and nothing of it is done on the window's thread or with a lock of the tab held.
- **Writing** is on a thread of its own behind a queue of 64 lines. When it is full, lines are dropped and counted. So a disk that does not answer costs lines and never time of the window.
- **Hidden** is read at the end of each turn (`NSApplication.occlusionState`). A change of it wakes the loop, so the value is current.
- **Locked** is asked by the thread that writes (`CGSessionCopyCurrentDictionary`, `CGDisplayIsAsleep`), because the answer can take some milliseconds. It asks for each line. It also asks once a second while the window's thread has turns, so that a moment that began behind a locked screen and ended after it is known. A line that began up to 2 s after the last moment in which the screen was found locked is dropped. Without turns nothing is asked and the thread sleeps.

## Tests

`src/key_look_tests.rs` looks at stand-ins: one that does not read, one that sleeps, one that works and one that macOS holds back because it is of the background class. `tests/slow_record.rs` holds up each stage with a stand-in and looks for its line: `rustermd` that answers late to a key or for a screen, a program that prints late, a window that is not served, a command that takes long. It also checks that a key without an echo gives no line, and that no text gets in. The unit tests in `src/slow_record.rs` cover the run loop, the parts, a turn in time, the hidden window, the locked screen, answers and screens that come in another order, the size of the files, and a disk that does not answer (a named pipe that nobody reads). `the_cost_of_a_frame` is ignored by default. It compares a window with the record and one without: in a debug build at a load of 30 to 40, both took 1.1 to 1.4 ms for a frame (median of 2000, four rounds each), and neither was faster in all of them.

The tests put the answer about the lock in from outside, so they also pass on a locked Mac. No test opens a real window or locks the screen, so the order behind the observer of winit is read from its source (0.30.13), and what macOS says of a hidden window and a locked screen is not tested.
