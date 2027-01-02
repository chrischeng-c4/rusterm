# A message to a tab leaves the draft alone

Issue [#238](https://github.com/chrischeng-c4/rusterm/issues/238). `msg send` and `tab send` type into the terminal of another tab. Before this change they typed at once, so a half written draft in the input box of Claude Code was sent together with the message. Now Rusterm looks at the box first, puts a draft aside, sends the message, and sees that the draft is back. When it is not sure, it does not type and says why.

## Rules

| What the tab shows | What Rusterm does |
|---|---|
| Claude Code, empty box | Types the message, without `Ctrl+S` |
| Claude Code, a draft and nothing stashed | `Ctrl+S`, the message, Enter. Claude Code brings the draft back by itself |
| Claude Code, a draft and a stash | Does not type: there is one place for a stash, and the older one would be lost |
| Claude Code, a question that waits (permission, choice, trust of a folder), a menu, `Ctrl+R` | Does not type |
| Claude Code, a draft with an open menu | Does not type: the menu hides whether another draft is stashed |
| Claude Code, shell mode with nothing after the `!` | Does not type: the message would run as a command |
| Antigravity (`agy`) | See [below](#antigravity-agy) |
| Codex CLI (`codex`) | See [below](#codex) |
| Another program that reports its state (not Claude Code, `agy` or `codex`) | Types as before when it does not wait for an answer, and the last key that went through this window was Enter or there was none. Otherwise it does not type |
| A program that reports nothing, such as a shell | Types as before. A half written command line is not protected |

The report of a program can stay after the program has ended. So when there is no box, or for another agent, Rusterm asks `rustermd` whether the shell shows an empty prompt. If it does, the tab is a shell.

These rules hold for `msg send`, for `tab send` with a text and Enter, and for the MCP tools of both. `tab send --no-enter` and `tab send` with an empty text type exactly what they are told, on purpose. Only several lines without Enter go through the look with the blank (step 2 below), when Claude Code shows an empty box. When Claude Code has bracketed paste off, they are not typed, also when no box can be read. While it asks something they are typed as before, with bracketed paste or without. A pasted text with any control character counts as several lines, and so do keys with a Return next to other letters. Behind a draft they are typed as before. Two cases differ: when they have waited for Claude Code to start, or when the user has scrolled up in the tab, they are not typed behind a draft. Rusterm tries again as for every reason that can pass, and then the sender hears it.

**Auto-Ask** runs in `rustermd` and not in the queue of the window. It types only when `check_box_state` reports an empty, unstashed box with bracketed paste on, and never presses `Ctrl+S`: with a draft or a stashed draft the user is writing already, so the nudge is skipped. An open menu blocks only beside a draft, matching `deliver.rs`; whether Claude Code ever shows a menu beside an empty box is not shown. Auto-Ask holds back user keys with `hold_input` across its paste, the 35 ms pause, and Enter, re-checking inside the hold that the program still runs, no user key arrived since the decision, the tab is still `done` with nothing asking, and the box is empty. It emits its notice only after Enter is written, and its writes do not count as user input. It works like this only after `rustermd` was updated.

## A program that was stopped

Issue [#375](https://github.com/chrischeng-c4/rusterm/issues/375). A report is tied to the job that had the terminal when it arrived: its process group. `rustermd` drops the unfinished reports of a job when the shell has the terminal again, which it sees after it has read output, and at a prompt mark (OSC 133). Claude Code does not report again after `fg`.

So before a report goes, `rustermd` keeps a copy when the job is **stopped**. From then on the unfinished report is not shown, and the tab is a shell: a text is typed at the shell, keys that waited for Claude Code are not typed, and Auto-Ask does nothing. When the job has the terminal again, the report is back and the rules above hold as before `Ctrl+Z`. A `done` or `error` stays shown meanwhile, as after the end of a program. A shell that runs inside the job and marks no prompts has the job's process group, so `rustermd` does not see it as a shell.

A report comes back only when it is certain that it is not an old one. In doubt it is dropped, and the tab is as it was before #375.

- **The same processes.** At the first look after a report, `rustermd` notes the processes of the job that have the terminal as their input or output, each by its id and its start time (all of the job when none has). Each of them has to be there at the stop and at `fg`. So the report of a program that had the terminal and has ended does not come back, also under a wrapper that lives on, and a process id that another program has got by then counts for nothing. A helper without the terminal, such as `caffeinate` under Claude Code, may come and go.
- **Another user.** Nothing can be read about a process of another user. When the leader of the job is one, as with `top` or `sudo`, its report stays while the job is in front, and is not kept over a stop. Another such process, such as the `ps` that Claude Code runs while it starts, is left out. So a report that such a process sent below a leader of the user can come back after `fg`, also when it has ended.
- **Nothing newer.** A newer report of the same job takes the place of the kept one, also a `clear` or a `done`. So does a report that arrives while the shell has the terminal, whoever sent it, when it names the same record: it can be one of a job in the background.
- **Not in the background.** When the job is seen to run again without having the terminal (`bg`), the copy is dropped.
- Each job has its own copy. A second Claude Code that was started while the first one is stopped never gets the report of the first.
- This is all in `rustermd`, and the protocol has not changed. A restart of the window while a program is stopped changes nothing: the new window gets the report from `rustermd` after `fg`. A `rustermd` of an earlier version drops the report as before, until it was restarted.

What this costs after each piece of output: while the job in front has sent every report, one `tcgetpgrp` and a check that the job is still there (one list of its processes and one call for each). While a stopped job is kept, one list of each such job's processes, with two calls for each process. The calls for the open files of a process are made once after a report.

What it cannot see: a program that reported and ended before `rustermd` looked at its processes, a few milliseconds. Its report comes back when the rest of its job was stopped with it. A program whose stdin, stdout and stderr are all redirected, that writes its report to `/dev/tty` and ends under a wrapper before `Ctrl+Z`, has its report back after `fg`: it cannot be told apart from a hook that ends early and whose report has to stay. And a shell that reports with OSC 7501 by itself makes every stopped program in its tab lose the reports that it names.

## How the box is read

The screen is the only sign. `src/input_box.rs` reads the cells with their colours and attributes, not only the text. What it relies on was looked at in Claude Code 2.1.357 on 2026-12-23, at 100, 50, 30 and 24 columns, in both modes of its setting `tui`: `fullscreen`, and the default mode, which draws into the normal screen and hides the cursor.

- **The box.** Its lower edge is the lowest row that is `─` over the full width. Its upper edge is the next row above that ends with `─` in the same colour; it can carry the name of the session (`──── name ─`) or `↑ 14 more` for a tall draft. The first row between them starts with `❯`, or with `!` in shell mode. Only a draft that is taller than the box has neither. The place of the cursor is in the box, also when it is hidden. When any of this is missing, there is no box.
- **Empty.** Everything after the sign is blank or dim, and the cursor is right behind the sign. The placeholder (`Try "…"`) is dim, a draft is not. The default mode offers the rest of a command behind the text (`please /copy +5`): dim, with the cursor on its first letter. That letter is not text either.
- **Draft.** Everything else in a box: text, several lines, `[Pasted text #1 +11 lines]`, a shell command.
- **Only blanks.** For a message they count as an empty box. `Ctrl+S` does nothing for them, or brings an older stash back. So they are removed with Backspaces before a message of any length, and Rusterm looks until the box is empty: behind a blank a `/command` is not one. Auto-Ask does not remove them, and types nothing while they are there.
- **Stash.** A row ends with `draft stashed`: the one above the box in `fullscreen`, one of those below it in the default mode. Claude Code keeps these words whole, down to 24 columns. When the row for them is out of view, the box counts as not readable.
- **Menu.** The list for a `/command` or an `@path` takes the place of the row for the stash. So with a menu open nobody can see whether another draft is stashed, and a draft with one is left alone until it is closed. In the default mode the menu takes the place of all rows below the box. So a status line of the user that is indented like a menu is told from one by the row for the permission mode below it.
- **Question.** Claude Code reports that it waits (OSC 7501, `blocked`). The screen alone does not tell it: with a draft, a permission question is shown together with the box.

The box looks the same while Claude works. With vim mode in normal mode it looks as without vim mode, and typed letters would be commands there. A bracketed paste is inserted as text in both modes, and a pasted `/help` or `!ls` still works as a command. So a message to Claude Code is always pasted.

## The steps

They are one item in the queue of the tab ([window-and-rustermd.md](window-and-rustermd.md)). Keys that the user types meanwhile stay behind it, in their order.

1. Look twice, 150 ms apart, until nothing was typed, the box did not change in between, and the last keys of the user are in it ([below](#keys-that-are-not-drawn-yet)). With a draft: `Ctrl+S`, then look until the box is empty and the stash is there. If it is not, `Ctrl+S` may be bound to something else, and nothing more is typed. At this look too Claude Code must run with bracketed paste on.
2. A message with a line end or another control character is typed only when the input box reacts. A box on the screen does not say whether the program takes input at that moment. So the empty box gets a pasted blank first, and Rusterm looks until the cursor has moved by one. Then Backspace twice in one write, and it looks until the box is empty again. The second Backspace is one too many: the box of Claude Code leaves it out. At both looks Claude Code must still run with bracketed paste on. When they do not show within 1.5 s together, when another client typed, or when a question came up, the message is not typed, and the answer says so. When only the blank does not show, one Backspace is typed all the same, so that no blank stays when the program is slow. A second one could take a letter that the user typed before. In normal mode of vim it only moves the cursor, so the blank of a slow program can stay there, and the answer does not say that. The Backspace is not typed after a key of another client or at a question, so there a blank can stay in the box. It can stay too when the Backspaces do nothing, or when `rustermd` does not answer. The answer says so each time. The blank and the Backspaces do not count as keys of the user ([below](#keys-that-are-not-drawn-yet)) once the box is empty again. Behind a draft it is left out: that `Ctrl+S` put the draft aside shows the same. A message without such a character goes without it. In normal mode of vim Backspace only moves the cursor, which looks the same. The blank stays there, and the message comes to stand before it, so a `/command` is still one.
3. Paste the message, then look until the box holds **exactly** the message: its whole text apart from blanks and symbols such as emoji, or one `[Pasted text #2 +4 lines]` with its number of lines and nothing else. The screen does not always have all parts of an emoji, so symbols may be missing in the box, but it has none that the message does not have as often. The sign must be `!` only when the message starts with it. So a letter or a paste of the user that came in unseen stops it here. Of a message that is taller than the box only the end is in view, and only that is compared. Then wait 200 ms and look once more: when the box is not the same, when another client typed, when a question came up, or when Claude Code does not run with bracketed paste on, stop. When the box does not hold the message and bracketed paste is off by then, or the shell shows an empty prompt, nobody knows what became of the message, and the answer says that. Otherwise press Enter. The wait is longer than the 150 ms of step 1. So when a paste of the user with the same number of lines was mistaken for the message, the message itself is in view by then.
4. The message is sent when the box is empty, when something covers it, or when it holds the draft again and the stash is gone. With a menu open the stash cannot be seen, and then the box must hold the same draft as before. Any other change, such as a new line, is not "sent". When the box is empty and the stash is still there, press `Ctrl+S` once and look again.

A message that ends with `\` gets a blank behind it. Without it the Enter would only make a new line. A message with nothing that can be pasted, such as a lone Escape, is refused before the first key.

Each step has 1.5 s for its looks, the one for the draft that comes back 1 s. A look says how the tab was when `rustermd` was asked. When the answer took longer than 200 ms, Rusterm looks again before it types, and types nothing when that does not get better. A whole message took about 0.5 s in the measurement.

**After a stop** Rusterm never deletes text and never presses `Ctrl+S` while the box may still receive the message: that could stash the message and lose the draft. The draft stays stashed, and the answer says so. The user gets it back with `Ctrl+S` once the box is empty; with the message still in it, that key would put the message over the draft.

## Keys that are not drawn yet

Issue [#265](https://github.com/chrischeng-c4/rusterm/issues/265), extended to `agy` and `codex` in [#560](https://github.com/chrischeng-c4/rusterm/issues/560). A key that was typed right before the message is not on the screen yet. Claude Code needed 3 to 11 ms for it, but on a busy Mac it can take longer than any fixed limit. A box that is read too early looks empty, and the message is typed behind the letters. So Rusterm compares the box with what it has written.

For Claude Code, the box is compared with the end of the last run of text as below. For `agy` and `codex` (`src/deliver_agent.rs`), there is no stash and the box has to be empty before pasting, so Rusterm uses the same `LastKeys` timer on the empty box (`""`): a text key that is not in the box stops a message that came within 10 s of it (`NotDrawn`), and any other key (arrows, Escape, Backspace, Enter, Ctrl+C, Tab, mouse button) waits until the key is 1 s old. Because each try of the message queue counts from its own start, a key that never enters the box (for example a command letter in a full-screen view, or `0`/`1`/`2` answering a survey or a menu) stops delivery only temporarily and a later try after 10 s gets through.

The queue of the tab writes all keys of this window, in their order. It remembers the end of the last **run** of text (32 letters at most), whether another key came after it, when the last key was written, and the last 256 letters that were typed before the run. They stay in the memory of the window and are never logged. This costs no request to `rustermd`, and the thread of the window does nothing for it. A program takes its keys in order: when the last run is in the box, everything that was typed before it is done too.

| The last keys | When the box counts as read |
|---|---|
| Text, also Chinese or a text that an input method has committed, and a short paste | The text in front of the cursor ends with it. The rows of the box are joined and blanks do not count, so it does not matter where a line is broken. The `!` of the shell mode counts as a letter, also in front of a pasted command. The last letters are enough when at least two of them are different and they were not typed before: in vim `i` and `hello` are one run, and the box shows `hello` |
| The same, but the box cannot prove it: one letter, or one letter repeated; a text that was typed before too (`abc`, an arrow, `abc`, or a long `hahaha`), because the box may have ended with it already; a blank or an emoji at the end (they are not compared); a paste that is shown as `[Pasted text #1 +4 lines]` or `[Image #1]`, also after ⌘V with a picture, which is an empty paste (#301) | It looks right, and the last key is 1 s old |
| Every other key: arrows, Escape, Tab, a shortcut, a deletion, Enter, a mouse button (it moves the cursor), a key that answers a question, also one that another tab sends with `--no-enter` | The last key is 1 s old |
| Reports of the wheel, of a mouse that moves, and of the focus | At once, they do not count |

- **Text that is not in the box** stops the message: nothing is typed. A try that does not find it in two looks, 150 ms apart, leaves the queue. So the keys that the user types meanwhile are held for that long only, once for each sender. For a key that the box cannot prove, a try waits in the queue until the key is 1 s old. It is repeated for 5 s, as every reason that can pass by itself. A Claude Code that does not draw at all ends here, and the sender hears why.
- **The end of this rule**: text that was written more than 10 s before the message came does not stop it. Not all letters are drawn: in the normal mode of vim they are commands, and `?` in an empty box opens a help. Nothing on the screen tells such a letter from a Claude Code that hangs: an idle one draws nothing for it, and the normal mode of vim has no sign of its own. So the time decides. When the letters are still not there and the message is taller than the box, Enter is not pressed: nobody can see then what stands in front of it. That ends when the last key is 60 s old. A Claude Code that hangs for so long is rare, and without an end one command of vim would stop every tall message from then on. The time counts from when the message came, so one message never outlasts the wait by its own tries.
- What was seen is not looked for again. So the next message waits only for keys that came after that.
- Text that an input method still composes, such as Zhuyin before it is committed, is not written to the tab yet, and Rusterm does not look for it. What was committed before is the draft. When the user commits the rest, it waits in the queue like every key and goes behind the draft that is back.
- `!` in an empty box switches to the shell mode. As long as it is not drawn, it stops the message as every letter does, and then the shell mode does. A later key does not change that, except an Enter behind a command, which ends the mode. So an empty box without the sign stops a message for 10 s after `!`, also when the user has deleted the `!` again. The mode is compared once more before the Enter. Of a message that is taller than the box the sign is out of view, so there the rules above are all that keeps it from running as a command (see the [limits](#limits)).
- `/` and `@` stand in the box and open a menu. When they are drawn, the rule for the menu holds. After a Tab that completes a word the box has to wait for 1 s, as after every key that is not text.
- Without a box there is nothing to compare, and the rules above say what happens.

## Waiting, and the answer

When a rule says "does not type" and the state can change by itself, the item leaves the queue, so the user can finish the draft or answer the question. Rusterm looks again every 250 ms for 5 s. A message belongs to the program that it met first: a Claude Code, or an agent that waits for the user. No other one gets it, and the sender hears that the program has ended. The wait is on a thread of its own: neither the window nor other commands wait for it. It is so short because a command has 15 s in all, and the last try has to end in this time. For `msg send` to a reporting agent tab that is `Running` or `Waiting` (or already has queued messages ahead), the message waits in the tab's queue and `--when-idle` means this default (see [message-queue.md](message-queue.md)); when its turn arrives and a user draft or question blocks delivery, the message stays queued and is retried later without becoming `failed`.

The sender gets one of two answers when it is over:

- **Sent.** The message was in the box, and left it after the Enter. `draft` says what became of a draft: `restored`, `stashed` when it did not come back, or `unknown` when a menu or a question covers the box.
- **Not sent**, with the reason. `tab send` answers with an error, `msg send` with the status `failed` for this tab. `@all` works on all tabs at once and gives one result for each.

A sender that goes away before the first key of its message was typed takes the message with it, also when it goes while Rusterm looks at the box. Once Rusterm has begun, it finishes the item. So after a time-out the error says "nothing was typed" as long as no key was pressed, and then the message can be sent again.

A tab whose program reports nothing gets its text as before, and the answer comes when it is written. The program can turn out to be one that reports, because the window hears of it a little later. Then the rules above hold, and the answer waits for them.

| Reason | Tried again for 5 s |
|---|---|
| The program waits for an answer of the user | yes |
| The input box has a draft, and another one is stashed | yes |
| The input box is in shell mode | yes |
| The input box cannot be read | yes |
| A menu is open at the input box, so a stashed draft would not be seen | yes |
| The input box changes all the time | yes |
| What the user typed last is not to be seen in the input box yet; wait 10 s and send it again. Several lines without Enter, and a message for a box with only blanks, can need 60 s | yes |
| A line may be half written in this program; Enter or Ctrl+C there ends it | yes |
| Too much input waits for this tab | yes |
| The message has no text that can be pasted; keys go with `--no-enter` | no |
| `Ctrl+S` did not put the draft aside | no |
| The input box did not react to a key as it should; the message was not typed, and a blank may be in the box when the answer says so | no |
| A question came up, or something else typed into the tab, before the message was typed; a blank may be in the box | no |
| `rustermd` answers too slowly; the message was not typed | yes, unless the draft was put aside already |
| The input box has a draft; several lines without Enter were not typed | yes |
| The input box does not hold exactly the message; Enter was not pressed; the message can still be in the input box | no |
| The input box could not be read after the message was typed; Enter was not pressed, and the message may have arrived | no |
| The message is in the input box, but the program did not show that it still takes input; Enter was not pressed | no |
| A question came up while the message was typed; Enter was not pressed | no |
| Something else typed into the tab before the message; Enter was not pressed | no |
| Something else typed into the tab behind the message; it may have been sent with that | no |
| The message is still in the input box after Enter | no |
| The program has ended, or the tab was closed | no |
| The program has ended, or the tab was closed, after the text was typed, or while the paste of a message was on its way: Enter was not pressed, and the message can still be in the input box. A tab that was closed with ⌘W can be brought back | no |
| The program has ended, or the tab was closed, while the Enter, or a write that can submit (keys, or a text for a shell), was on its way: the reason is that of a lost connection, it may have been sent | no |
| The program has ended, or the tab was closed, after only a blank or a Backspace was typed: the message was not typed, and a blank may be in the input box | no |
| `rustermd` did not answer; the message was not typed, and a blank may be in the box when the answer says so | no |
| The connection was lost while the message was typed; it may have been sent. No part of a message is typed a second time | no |

**A half written line** is checked only for a program that reports its state and is neither Claude Code nor an agent in `AGENTS` (`agy`, `codex`): letters and pastes make one, Enter and Ctrl+C end it. An empty paste (⌘V without a text, #301) changes nothing. The keys Up, Down, Ctrl+P and Ctrl+N make one too, because they can bring back an older prompt; it stays one when Down leads back to an empty line. Escape, other arrows, page keys, other control keys and the mouse change nothing, and neither do keys that answer a question. For `agy` and `codex`, the box itself decides together with [keys that are not drawn yet](#keys-that-are-not-drawn-yet): deleting a text, returning to an empty box with Down, closing a full-screen view with Esc, or answering an unreported survey or menu with one key no longer leaves a permanent block.

## The shared way: an agent whose box can only be read

Issue [#438](https://github.com/chrischeng-c4/rusterm/issues/438). An agent
whose input box has no stash is typed into in one way
(`src/deliver_agent.rs`): look until the box rests, paste, look again, press
Enter once, and see that the box is empty. A text in the box is never joined,
a question gets neither the text nor an Enter, and no Enter is pressed a second
time. The table has `agy` and, since
[#442](https://github.com/chrischeng-c4/rusterm/issues/442), `codex`.

| The shared way asks the agent | For `agy` | For `codex` |
|---|---|---|
| which program its report names | `antigravity` | `codex` |
| the names of its process, to know it before the first report | `agy`, `antigravity` | `codex`, also below a `node` in front |
| what is in the box: empty, a text, shell mode, or not known | [below](#antigravity-agy) | [below](#codex) |
| whether the box holds exactly this message, also as a mark for a long paste | [below](#antigravity-agy) | [below](#codex) |
| what is pasted | the message, with a blank behind a final `\` | the message with a blank behind it, and one in front of a first `!` |
| what else stops the Enter | nothing | shell mode, an open menu |
| which report counts | that of `agy`, [of this run](#a-report-of-an-earlier-run) | that of `codex`, of this run |

Before the first report of an agent, a text with Enter is not typed when its
process runs in front, also when the report of another program is still in the
tab. Both ways of writing look: the direct one of the window, for a tab without
a report, hands the message over.

### A report of an earlier run

A `done` or `error` stays in the tab when its program has ended. So an `agy` or
`codex` that is started again must not count it: it can be asking to trust its
folder. `rustermd` says which job sent a report, and it has to be the job in
front.

A `rustermd` of an earlier version does not say it:

- For `codex` it then cannot be told, and no `done` or `error` counts. The sender
  hears that. Pressing Enter in the tab once, with an empty box, ends it: a `done` or
  `error` that the user has seen becomes `idle`.
- For `agy` they count, as in 0.9.2: an `agy` that has just finished is the most
  common receiver. So there an `agy` that was started again can be typed into
  before its first report.

The other states count, because such a `rustermd` drops them when their job
loses the terminal.

`codex` is also looked for below a `node` in front, as an install with npm
starts it. That is not done when the `node` has itself reported another program,
such as Claude Code with a `codex mcp-server` below it. With an older `rustermd`
it is not done when the report names `claude-code`.

**Claude Code does not use this way.** Its own puts a draft aside and gets it
back (`Ctrl+S`, the stash), shows with a blank that the box takes input, waits
for keys that are not drawn yet, compares only the end of a message that is
taller than the box, and counts a message as sent by other signs. To fit that
in would change what it does, or make the shared way carry all of it for one
agent.

## Antigravity (`agy`)

Issue [#414](https://github.com/chrischeng-c4/rusterm/issues/414). `msg send`,
`tab send` with a text and Enter, and the MCP tools of both. The measurements
are in [agy.md](agy.md). There is no stash: a draft is never put aside, and a
message waits or is refused.

| What the tab shows | What Rusterm does |
|---|---|
| Empty box: `>`, the cursor in the third column, and `? for shortcuts` below (`esc to cancel` or `Press up to edit queued messages` while it works), with or without a background task list below it | Pastes the message, sees that the box holds exactly it, and presses Enter |
| A text in the box | Does not type |
| Shell mode | Does not type |
| `agy` runs in front and has not reported yet (it can ask to trust the folder) | Does not type a text with Enter. The name of the program in front tells: `agy`, or `antigravity`, which the Homebrew command starts |
| A question (`blocked`) | Does not type |
| Empty box, and the last keys may not be drawn yet | Does not type (`NotDrawn`): text waits for messages that came within 10 s, other keys for 1 s |
| `agy` works | The same as above: `agy` queues the message and handles it once after the turn |
| No box that can be read, also without bracketed paste | Does not type, and says so |

Each of these is tried again for 5 s, and then the sender hears the reason. The
message is pasted, never typed as letters. The two looks before the paste are
150 ms apart, and the box, the keys of others and the state must not change in
between. After the paste, 200 ms later, the same is looked at again, so a
question that came up gets no Enter. The message is sent when the box is empty
after Enter. When that does not show, the answer says that the message may still
be in the box. A message that `agy` shows as `[Pasted text #1 +N lines]` counts
when N is its number of lines, and `[Pasted text #1 N chars]` when N is its
number of letters.

When `agy` 1.6.5 runs one or more background tasks (#512), it draws task rows
starting with `● ` and a second full-width `─` line below the input box, with
`N task(s) · /tasks` in the footer. Rusterm reads the box as usual with the same
checks (`>`, cursor position, draft, shell mode, question). Unrecognized rows in
the task section or an unrecognized footer are still refused. For background-work
handover (#567), `input_box::agy_resting_background` separately checks whether
the footer starts with `? for shortcuts` and names only allowed background kinds
(`esc to cancel`, queued-message hints, and truncated footers mean wait). All
input-box rules above (draft, stashed draft, menu, shell mode, question,
scrolled up, unreadable box, and keys not drawn yet) continue to hold when
`turn_over` allows a handover during `Running`; see
[message-queue.md](message-queue.md#3-queue-behavior).

When a pasted message is taller than the `agy` box (#512, #540), `agy` keeps `>`
on the first row inside the box and replaces that line with `↑ N more lines`.
Before pasting, the box must still be empty. After pasting, Enter is pressed
without depending on `agy`'s exact soft-wrap break positions inside a paragraph:

- The visible rows below the indicator must contain at least one non-whitespace,
  non-symbol character and match the exact tail of the message paragraph by
  paragraph. Every `\n` aligns with a row boundary (missing paragraphs, merged
  paragraphs, and added or missing blank lines are refused). Within a paragraph,
  ASCII spaces, tabs (`\t`), and fullwidth spaces (`\u{3000}`) may be omitted
  only at soft-wrap boundaries between rows (matching what the screen reader
  trims at each row end); internal spaces and `\u{3000}` must match. Tabs
  (`\t`) may match zero to eight ASCII spaces on screen, and trailing whitespace
  at the end of a paragraph is ignored. Symbols (such as emoji) must match
  exactly in cut `agy` boxes: dropped or missing symbols are refused because
  they have not been measured on real `agy`.
- A mid-paragraph cut must hide at least one non-symbol character (or a
  whitespace run whose display width in terminal columns is at least
  `width_lo = max(cols - 4, max_visible_row_width)`, capped at `cols - 2`), and
  the cut point must be a plausible soft wrap: the last hidden line of the cut
  paragraph must not leave room at `cols - 4` (capped at `cols - 2`) for the
  start of the first visible row (for a cut not at whitespace, the next
  character; for a cut at whitespace, the whitespace plus the first visible row),
  counting tabs either as width 0 or as advancing to the next 8-column stop so
  mixed CJK/space/tab lines are not refused. Short prefixes such as `甲` before
  `乙` on an 80-column screen are refused.
- Because the hidden prefix cannot be seen on screen, Rusterm verifies `N`
  against the tight line-count range `[min, max]` of the exact missing prefix
  before the visible cut point (matching without a fixed character-count cap):
  each empty hidden paragraph counts as 1 line, and each non-empty hidden
  paragraph is bounded between greedy wrapping at `cols - 2` (dropping ASCII
  space runs at wrap breaks, treating `\t` as width 0) and the larger of
  character and word wrapping at `width_lo` (treating `\t` as advancing to the
  next 8-column stop). A whitespace-only mid-paragraph prefix counts by its
  column width instead of collapsing to 1 line. If nothing is missing from the
  message or `N` is outside that range, Enter is not pressed.

Limit: a few unseen characters typed on the same first line of a tall wrapped
paragraph cannot be detected from the screen alone when the hidden line count
stays inside `[min, max]`. The pre-paste quiet checks and `now.typed != writes`
still guard against keys arriving in that window. A tab (`\t`) that falls
exactly at a soft-wrap boundary can also cause a complete message to be refused
when `agy` expands it to 8 columns on the next line (for example,
`甲×32 + "  " + 乙×5 + "\t" + 丙×34` before `丁` at 80 columns and wrap width
76): the character-wrap plausibility check drops `\t` at the break and the
word-wrap check counts an extra line. That case has not been measured on real
`agy`; if it occurs, Enter is not pressed, the message stays in the input box,
the failure reports that it can still be there, and it is never sent wrongly.

When either check fails, Enter is not pressed, the failure reason states that
the message can still be in the input box, and the message queue
([message-queue.md](message-queue.md)) enters an unclear-delivery hold instead
of sending the next queued message behind it. When the check passes, both
cases deliver once after a turn ends without blocking later queued messages.

Ctrl+C does not empty the box of `agy`, so a text that is left there after it
stops a message, because the box is read. When a question comes up after the
paste, the sender hears that the message can still be in the input box. A text
that ends with `\` gets a blank behind it, as for Claude Code; what `agy` does
with an Enter behind a backslash was not measured. A report of `agy` that stays after it
has ended is told from a running one by the empty prompt of the shell, as for
Codex. `tab send --no-enter` types exactly what it is told, as before.

## Codex

Issue [#442](https://github.com/chrischeng-c4/rusterm/issues/442). The same
commands as for `agy`, and no stash either. The measurements are in
[codex.md](codex.md#messages-the-input-box-measured-2026-12-27).

| What the tab shows | What Rusterm does |
|---|---|
| Empty box: `›`, the cursor in the third column, nothing but the dim placeholder | Pastes the message, sees that the box holds exactly it, and presses Enter |
| A text in the box, also with the cursor at its start | Does not type |
| Shell mode | Does not type |
| `codex` runs in front and has not reported yet | Does not type a text with Enter |
| A question (`blocked`) | Does not type |
| An open menu above the box | Does not type |
| Empty box, and the last keys may not be drawn yet | Does not type (`NotDrawn`): text waits for messages that came within 10 s, other keys for 1 s |
| `codex` works | The same as with an empty box: the message reaches the model at once |
| No box that can be read: the cursor is hidden or outside the box, or there is no bracketed paste | Does not type, and says so |

The box is read only when the cursor is shown and stands in it. It is the rows
with the colour of the row of `›`, or what is between two rows of `─` when the
terminal does not answer the colour queries. A message that `codex` shows as
`[Pasted Content N chars]` counts when N is its number of letters. Of a message
that is taller than the box only the end is in view, and only that is compared.

**Never a command of the shell.** A message whose first letter is `!` gets a
blank in front, so `codex` sends it to the model as text. Enter is not pressed in
shell mode. A box of the user that is in shell mode gets nothing. In Claude Code
`tab send '!ls'` runs the command, on purpose; in a `codex` tab it does not.
`tab send --no-enter` types exactly what it is told.

**Menus.** Every message gets a blank behind it: the menu of `codex` for a last
word with `@` or `$` would take the Enter, and `codex` removes the blank from what
it sends. Enter is not pressed while such a menu is open. A message that ends
with `\` needs nothing else.

**Commands with `/`** work as when the user types them: `tab send /status` runs
it. `msg send` puts the name of the sender first, so its text is never a command. A text that starts with `/` and has more lines is not typed: `codex` would drop them. So a text of several lines that starts with a path such as `/tmp/x` is refused too.

**The first report.** `codex` draws a box before it asks to trust a folder. So
nothing is typed until the `codex` in front has reported in this run
([above](#a-report-of-an-earlier-run)).

The message is sent when the box is empty after Enter. When that does not show,
because the text is still there (seen once in three tries while `codex` worked)
or because a command has opened a page over the box, Enter is not pressed again
and the answer says that nobody knows. A text that stays in the box stops the
next message until the user sends or deletes it. The window shows nothing about
it; that would need a design first.

## Delivery states

Every delivery attempt passes forward through one state machine (`Stage` in `src/deliver.rs`), with the same transitions for queued and direct sends:

| State | Begins with | Known | Not known |
| --- | --- | --- | --- |
| `Untouched` | The message has its turn in the input of the tab. Only looks | Nothing of ours was typed | |
| `Prepared` | `Ctrl+S` for a draft, or the blanks that show that the box reacts | No text of the message was typed | Whether the draft or a blank is where it should be, until a look shows it |
| `InBox` | The first byte of the text | We pressed no Enter | Whether all of it is there, or somebody else pressed Enter |
| `Entered` | The Enter is handed over | It may be sent | Everything else, until the box shows that it is gone |

The step out of `Untouched` is one decision made once (`Call::begin`): a withdrawal or a sender that left wins before it, and never after it. The result carries the state and the reason (`Answer::Not { stage, why, stashed }`), so queue retry and hold decisions follow from `stage` instead of two lists of reasons:

| Ended in | Queue | Sender hears | Keys of the user that wait behind it |
| --- | --- | --- | --- |
| `Untouched`, a reason that can pass | Waits, with the growing delay | `queued`, the reason | Kept, in order |
| `Untouched`, a final reason (no text, a command with lines) | Fails | Certainly not sent | Kept |
| `Prepared`, a look shows it clean: no blank, no stashed draft | As `Untouched` | As `Untouched` | Kept |
| `Prepared`, not clean | Fails, then `Hold` | Not sent; what is left (blank, stashed draft) | As today |
| `InBox` | Fails, then `Hold`. Never typed again | Not sent by Rusterm; the text can be in the box | As today |
| `Entered`, box seen empty | Delivered | Delivered | Kept |
| `Entered`, anything else | Fails, then `Hold`. Never again | Not known | As today |

## What stays open

| Moment | What can happen | Who notices |
| --- | --- | --- |
| Between the look and the first byte | A turn or a question begins, or the agent ends: the text stands in a place that was not looked at | The second look. No Enter. The sender hears that the text can be there |
| Between the look and Enter | A question comes up, and Enter takes its marked answer. An agent at rest does not ask by itself; it needs a turn that began in this moment | Nobody can prevent it. The result is "not known" or "delivered" |
| `rustermd` holds the input for Auto-Ask, and the window does not know it | The message comes right behind the Enter of Auto-Ask, into the turn that this began. Nothing is lost or joined | The second look sees the box |
| Another window or client types | The count of writes shows it only afterwards | The second look |
| The answer to a write is lost | The count of writes tells it, when nobody else typed; else not known | As today |

No change of the protocol of `rustermd` closes the first two. A request that compares and writes in one step inside `rustermd` would close the third and fourth and shorten the first two, and is left for a later iteration (not in 0.10.0).

Measured 200 times with a real `rustermd` and a stand-in (`measure_last_look_to_write_reply_200_times` in `tests/message_draft.rs`), the time from the last look (`snapshot` and `program_status`) to the answer of the write is:

| Look | Median | Longest |
| --- | --- | --- |
| Before the first byte | 0.798 ms | 1.666 ms |
| Before Enter | 0.807 ms | 1.065 ms |

## Limits

- A busy `agy` can have opened a question that it has not drawn or reported
  yet. An Enter in that moment allows it.
- A message that is typed into a shell before it has started `agy` is read by
  `agy` when it starts.
- An `agy` that never reports (an older version, or a subcommand) gets no text
  with Enter for as long as it runs. `tab send --no-enter` still types it.
- Keys alone (`tab send ""`, or Escape or Ctrl+C with the Enter that is the
  default) are typed before the first report too, and can meet the question
  about trusting the folder.
- Before its first report an `agy` is known by the name of the program in front
  only. A link counts as the file it leads to: macOS names the process after that
  file, not after the link. Under another name (a wrapper that stays in front, a
  copy or a binary with a name of its own) the message is typed as into a shell.
- Not measured with `agy`: a paste onto a question, a question that comes up
  while a message is queued, and the text below the box with a status line of the
  user or in other modes. A text there that Rusterm does not know is refused.
- `[Pasted text #1 N chars]` of `agy` was measured with ASCII only. Should `agy`
  count bytes there, a long line of Chinese is not recognised: Enter is not
  pressed, the text stays in the box, and the sender is told.
- A shell in whose tab the report of an `agy` stays, and that does not mark its
  prompt, gets no message: there is no box to read. `agy` takes its report back
  when it ends with `/exit`.
- After an update of Rusterm, the `rustermd` that still runs can be of an earlier version. Then `codex` gets no message after a turn, until Enter was pressed once in its tab, with an empty box.
- A `codex` that never reports (`codex exec`, `codex login`, an older version) gets no text with Enter for as long as it runs. `tab send --no-enter` still types it.
- Before its first report a `codex` is known by the name of the program in front, or of a program in the group of a `node` in front. Under another name the message is typed as into a shell. The install with npm was not tried.
- A `tab send` to `codex` that names a command and gets an error from it (`/model and words`) is answered as sent: the box is empty, and nothing tells the two apart.
- A menu of `codex` is known by the row "enter … esc close" above the box.
- Claude Code, `agy` and `codex` can change how their box looks. Then the box cannot be read, nothing is typed, and the sender is told. The tests use a stand-in and do not notice such a change.
- A question that appears between the last look and the Enter gets the Enter. That is some milliseconds. Keys of the user have the same risk.
- With vim mode in normal mode a `!command` before a blank is text and not a command. So one of several lines, or one for a box with only blanks, is not sent there: it stays in the box, and the sender is told.
- A report is lost at `Ctrl+Z` all the same when the program cleared it itself before it stopped, or when a process of the job that had the terminal has ended since the report, also a helper with the terminal. A program that writes nothing after `fg` has its report again when `rustermd` is next asked for it, so the window can show it late.
- For Claude Code, `codex` and `agy`, Rusterm knows only the keys that went through this window (`LastKeys`). After a restart of the window it does not know of keys typed before the restart; the box check itself still protects any text that is already visible in the box.
- The box can still be read too early in three cases: when a key that the box cannot prove (the second and third row of the table [above](#keys-that-are-not-drawn-yet)) is drawn more than 1 s late, when text is drawn more than 10 s late, and when another client typed the key, which gets only the 150 ms. The same holds for keys that went through an earlier window. Then the message is typed behind the key. The exact comparison before the Enter still stops it, except for a message that is taller than the box. A `Ctrl+S` of the user in that time can lose their stash.
- Claude Code reads a picture from the clipboard after ⌘V, and shows `Pasting…` meanwhile. Rusterm does not read that sign. When the picture takes longer than 1 s, the message can be typed before it, and the exact comparison before the Enter stops a message that has the picture in it by then.
- After 10 s a Claude Code that hangs cannot be told from one that draws nothing for a letter. The message is typed then, and can come behind the letters when it goes on. Enter is not pressed, and the sender is told.
- When the box ended with the same text, or with the same last two or more letters, before the user typed it again, and that text did not come through this window in the last 256 letters (an old prompt that Up has brought back, or a draft from before a restart of the window), it is taken for the new one. Then the 150 ms are the limit, as before.
- After a letter that is not drawn, such as a command of vim, a message that comes within 10 s is not sent. The sender is told.
- A message that is taller than the box can run as a shell command when a `!` is drawn more than 60 s late, when it came from another client or through an earlier window, or when Claude Code did not take the Enter behind the command as its end, for example because it chose a suggestion, and draws that more than 1 s late.
- Auto-Ask holds back user keys with `hold_input` across its paste, the 35 ms pause, and Enter, so keys typed meanwhile arrive after Enter in order. It skips when a draft is stashed, bracketed paste is off, or the box cannot be read; if a tab ends or input is dropped while waiting, nothing is typed and no notice is sent. An Auto-Ask line sent by an older `rustermd` still lacks this hold.
- A shell that does not mark its prompt (OSC 133) cannot be told from Claude Code that has ended with a result nobody has looked at. The message is not sent then, until the user has looked at the tab and the shell shows a new prompt.
- When the report of a Claude Code that has ended is still there and the shell is not at its prompt, a message is not sent, also when the prompt comes within the 5 s. The next message is.
- Without bracketed paste the box of Claude Code counts as not readable, also for several lines with `--no-enter`.
- While a text of the user is not to be seen in the box, for example after a command of vim, two kinds are not typed for 60 s at most: several lines with `--no-enter`, and a message for a box with only blanks.
- When a message stays in the box unsent, the keys that the user typed meanwhile are put behind it. They are not dropped.
- When `rustermd` answers late, or other input waits before the message, a try can take longer than the 15 s of the sender. The sender hears of a time-out then, although the message may still be sent: the exit code is 3, "not known".
- In the default mode a message that ends in a command with only its last letter missing (`please /compac`) is not sent: the letter that is offered looks like a typed one. The sender is told.
- For reporting non-shell agent tabs, waiting messages are delivered in FIFO order (`src/msg_queue.rs`, #510, [message-queue.md](message-queue.md)); for non-reporting targets, two messages that wait at the same time can still arrive in either order.

## Tests

`src/input_box.rs` tests the reading with screens like those of the measurement. `src/deliver_agy_tests.rs` holds the bytes and the refusals for `agy`, and `src/deliver_agent_tests.rs` those for `codex`, with a stand-in that draws the box as it was measured (`tests/support/fake_codex.rs`). `src/deliver.rs` tests the steps against a model of the box, with each way to stop. `tests/message_draft.rs` uses the real window, control socket and `rustermd` with a stand-in for Claude Code. `src/last_keys.rs` tests what counts as drawn. In the tests for late letters the stand-in takes the keys only when the test opens a gate, so they do not depend on the speed of the machine. The rule for late keys was not tried on the real Claude Code.

The same code was tried by hand on the real Claude Code 2.1.357 on 2026-12-23, in a test process with its own settings folder and without the API, in both modes of `tui`:

- **Sent alone, and the draft was back:** six lines right behind the letters `ok`, a message with the same number of lines as a pasted draft, one that ends with `\`, one that ends with a part of an `@path`, with a directory (`@src`) or with a part of a command (`please /co`), `!echo hi`, Chinese and Thai text, emoji, a long text at 30 columns, a draft whose menu was closed, a draft that is only an emoji, and a draft above a status line with `padding` 2. Accents that come in parts were tried in the default mode only.
- **Not typed, with the reason:** behind a lone `!`, after a `Ctrl+S` of the user and a letter, with an open menu, `please /compac` in the default mode (see the limits), and at a permission question, with and without a draft. That question was still open afterwards, and after Escape the message was sent.
- **`/help`** was sent, and `draft` was `unknown`, because its page covers the box.

The look with the blank was tried on the real Claude Code 2.1.358 on 2026-12-25, in a test process without the network and without a login, in both modes of `tui`, with and without vim mode. No Enter was pressed there. The box showed the blank and the Backspaces after 1 to 19 ms, and one more Backspace changed nothing. `/help`, `!ls` and several lines were taken afterwards as without it. `Ctrl+S` changed nothing in a box with one blank, and brought the stash back when there was one. With vim mode in normal mode the blank stayed, `/help` before it was a command, and `!ls` was not.
