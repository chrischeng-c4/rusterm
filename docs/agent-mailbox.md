# Agent mailbox: design

**Status: draft, 2026-12-23. It waits for the answers of the outside dispatcher (section 13), which can change the design. Not approved. No code implements it, and nothing was measured yet. Planned for after 0.8.1.** The screens are only described here; their artboards come later and need the user's approval before they are built.

Issue: [#252](https://github.com/chrischeng-c4/rusterm/issues/252). Related: [#34](https://github.com/chrischeng-c4/rusterm/issues/34) (messages between sessions), [#96](https://github.com/chrischeng-c4/rusterm/issues/96) (delivery gate), [#238](https://github.com/chrischeng-c4/rusterm/issues/238) (a message leaves the draft alone, [message-and-draft.md](message-and-draft.md)), [Ember bridge](ember-bridge.md), [control plane](control-plane.md).

## 1. The problem

Agents on this Mac cannot reach each other unless they share a harness and a login. The user wants Rusterm to carry the conversation, so that it depends on neither.

**The case that must work.** An outside dispatcher is an agent session that runs in another app, under another login. It is not a Rusterm tab. It manages many sub-sessions. It hands a requirement to a session in a Rusterm tab, and the answer comes back to the sub-session that needs it. The user talks to one window for all of this.

## 2. What exists today

Read in the code at `d483928`.

| Fact | Where |
|---|---|
| `msg.send` types `[Message from <label>] <text>` and Enter into the terminal. Since #238 it looks at the tab first: a draft in Claude Code is put aside and comes back, and nothing is typed into an open question. When it is not safe it tries again for 5 s, and then the message has failed. It is not kept. A shell still runs the text. | [message-and-draft.md](message-and-draft.md), `rpc_msg_send` in `src/lib.rs` |
| The label is a parameter of the caller. Nothing checks it. | same |
| `--when-idle` is accepted and changes nothing. | `src/cli.rs`, [control-plane.md](control-plane.md) |
| The history has 500 entries, in the memory of the window. A restart of the window empties it. | `MessageHub`, `src/lib.rs` |
| Only the window serves the control socket. With the window closed there is no `msg`. | `src/control.rs` |
| The caller is found from environment variables that the client sends (`_caller`). The server checks that the session and the profile fit together, not that the caller runs in that tab. | `send_request`, `src/cli.rs`; `scoped_control`, `src/lib.rs` |
| A caller in a tab reaches its own profile. An outside caller reaches the selected profile, and with a tab UUID any tab of any profile. | `scoped_control`, `named_profile` |
| Only tabs have an address. An outside program can send and can never get an answer. | |
| Each tab has a UUID that survives a restart, a move, a rename and a reopen. `workspaces.json` has it, with the profile, the workspace and the last session name. | `src/tab_id.rs`, `src/store.rs` |
| `rustermd` already reports UUID, profile and shell pid of each of its tabs. | `SessionInfo`, `src/daemon.rs` |
| An older `rustermd` answers a request that it does not know with an error and goes on. Replacing it ends all tabs. | `src/daemon.rs`, [ember-bridge.md](ember-bridge.md) 8.1 |
| SQLite is a dependency already (Hive). | `Cargo.toml`, `src/hive/store.rs` |

So `msg.send` is remote typing, not a mailbox. It keeps its place for that.

## 3. The design in short

- **A mailbox file for each channel**, in its data folder. The `rusterm` command and `rusterm mcp` read and write it directly. There is no new process and no change of `rustermd`.
- **The receiver reads by itself.** The text of a message is never typed into a terminal.
- **A receiver is woken in one of three ways**: a command that ends when mail arrives, a mark in the window, and later one fixed line that is typed when the tab is idle.
- **Tabs and registered outside participants have addresses.** An outside participant can add a sub-address for each sub-session.
- **An answer goes to the address of the message that it answers.** Nobody types the address of an answer.
- **Contact between profiles, and with the outside, is off.** The user allows it for each pair, in the window.

```mermaid
flowchart LR
    subgraph out[Another app, another login]
        sub1[sub-session a]
        disp[outside dispatcher]
    end
    subgraph box[Data folder of the channel]
        mail[(mail.sqlite3)]
    end
    subgraph rus[Rusterm]
        tab[agent in a tab]
        window[window: allow, list, delete]
        rustermd[rustermd: fixed line when idle]
    end
    disp -- rusterm mail send --> mail
    mail -- rusterm mail wait, read --> tab
    tab -- rusterm mail reply --> mail
    mail -- wait on a/b/c --> sub1
    window --- mail
    window -. step 4 .-> rustermd
    rustermd -. step 4 .-> tab
```

### The case, step by step

1. The dispatcher runs `rusterm mail send --as dispatcher/case-17 "Work/app:review" --wants-answer --key case-17-1 --stdin`. The first time, Rusterm refuses, keeps no text, and the window asks the user. After the user has allowed the pair, the dispatcher sends again.
2. The message lies in the mailbox. The tab has a mark. If its agent left `rusterm mail wait` running, that command ends, and the harness wakes the agent.
3. The agent runs `rusterm mail read`. It gets the text as data, with the sender.
4. It has a question: `rusterm mail reply m-4kq9 --wants-answer --stdin`. The answer goes to `@dispatcher/case-17`.
5. The sub-session `case-17` waits on its own address and gets it. If it has ended, the dispatcher sees the message with `--all-subs`.
6. The answers go back and forth in one thread. At the end no message wants an answer, and the thread is quiet.

With steps 1 and 2 of section 12 this works, without a new `rustermd`.

## 4. Addresses

| Who | Written | Stored as |
|---|---|---|
| Tab in the profile of the sender | `workspace:tab` or its UUID | tab UUID |
| Tab in another profile | `Profile/workspace:tab` or its UUID | tab UUID |
| Outside participant | `@dispatcher` | its name |
| Sub-address | `@dispatcher/case-17` | name and sub-address |

- **A name is only used to find the tab when sending.** The message belongs to the UUID, so a rename or a move changes nothing. The names of that moment are kept for display.
- A name that fits several tabs is an error with the list, as today. A name that fits nothing is an error. A name never falls back to another profile: without `Profile/`, only the profile of the sender is searched, and for an outside sender `Profile/` or a UUID is required. A name with `/` or `:` in it needs the UUID.
- Names come from `workspaces.json`, so this works with the window closed. A name that changed a moment ago can be missing there; the UUID always works.
- Names of participants: `a-z`, `0-9`, `-`, at most 32. `@all` stays reserved. Sub-addresses: letters, digits, `.`, `_`, `-`, at most 64.
- **A sub-address needs no registration** and no tab. Rusterm does not know which exist; it stores and compares them. One allowed pair covers all sub-addresses of a participant.
- A temporary TTY tab has no address and cannot send.
- The address is the tab, not the conversation in it. When another conversation runs in the tab later, it gets the mail. The thread has the earlier messages.

There is no address for many receivers. "@all" across accounts is how one mistake reaches everybody.

## 5. Where the mail lives

`mail.sqlite3` in a folder `mail/` (mode `0700`, file `0600`) in the data folder of the channel. Each `rusterm` process opens it, does one transaction and closes it. A small file `bell` beside it is touched after each change; those who wait watch it with `kqueue` and use no time while nothing happens. They also look every 30 s, in case a wake was missed. The window reads the mailbox on a worker thread, never on its own ([window-and-rustermd.md](window-and-rustermd.md)).

| Place | For | Against |
|---|---|---|
| **File, used by each command (chosen)** | Works with the window closed, with any `rustermd`, after "Stop all" and for programs outside. An update needs no restart of anything. SQLite keeps order and writes whole messages. | Rules are applied by the program that writes, not by a guard. Long-running `rusterm mcp` processes keep old code. |
| `rustermd` | One process applies the rules | **Each correction of the mailbox would end all tabs.** An older one that runs has no mailbox. It ends with "Stop all". It would also store the text of other accounts in the process that holds all terminals. |
| The window | Nothing new | Closed window, no mail. This is the fault of today. |
| A process of its own | One process applies the rules, and it can be updated alone | One more thing to start, lock, replace and explain. It protects no better: every program of the user can open its file too (section 8). |

The process of its own is the next best. It becomes right when the mailbox has to talk to something outside this Mac, and it can then take over the same file.

**Updates.** The file has a version and the oldest version that may write it. A program that is too old changes nothing and says "restart this session's Rusterm MCP server" or "update Rusterm". A new version adds columns; it does not change the meaning of old ones. An older Rusterm without a mailbox ignores the folder. A damaged file is put aside and kept, the user is told, and a new one starts **with no pair allowed**.

**Preview.** Rusterm and Rusterm Preview have separate mailboxes, as they have separate everything. There is no mail between them. An outside participant chooses with the command, `rusterm` or `rusterm-preview`. Inside a tab of the other channel the command refuses and names the right one.

## 6. Messages and threads

A message has: a random id, a thread, sender and receiver, how the sender is known (section 8), time, text, "wants an answer", the message that it answers, and an optional key of the sender. Text only, up to 64 KiB. A file is named by its path; whether the receiver may open it is not the business of the mailbox. Long text comes from standard input, because arguments are visible in the process list.

| State | Meaning |
|---|---|
| `waiting` | Stored, not read |
| `read` | Handed out once by `mail read` |
| `answered` | A message in the thread answers it |
| `withdrawn` | Taken back by the sender before it was read |
| `expired` | Not read in time; the text is deleted |

`read` means that the text was handed to a program. It does not mean that the agent understood it, agreed, or did anything. **There is no state for the work**: no "started", no percentage (section 9).

**Open threads are calculated, not set.** A thread waits for the receiver of the last message that wants an answer and has none. `mail list --waiting-for-me` and `--waiting-for-others` show this. A dispatcher finds forgotten requirements this way.

**Order.** Messages to one address are handed out in the order in which they were stored. There is no order between different receivers.

**Duplicates.**
- Sending: a repeated `--key` of the same sender with the same content returns the first message. With other content it is an error. Without a key, two sends are two messages.
- Reading: "find the unread ones and mark them" is one transaction, so two readers never get the same message as new.
- If a reader stops right after `read`, the message is `read` and unanswered. It stays in `mail list --waiting-for-me`, and `mail show` prints it again. So a crash hides nothing.

**The receiver is gone.**

| Case | What happens |
|---|---|
| The tab is open, no agent runs | The message waits; the tab has a mark |
| The tab was closed | A new message by name fails: there is no such tab. An answer in an existing thread is stored, and the sender is told "receiver closed". |
| The closed tab is reopened | It has its UUID again, and its mail |
| The tab never comes back | The messages expire |
| The conversation was moved to the background | It cannot be traced to its tab. It gets no mail from other profiles or from outside; the message waits (section 8). |
| The sub-session has ended | The message waits at its sub-address, and the participant sees it with `--all-subs` |
| The Mac, the window or `rustermd` restarts | Nothing is lost. A `wait` that ended with its session has to be started again. |

**Limits** (proposals; the answers of section 13 can change them):

| Limit | Value | Why |
|---|---|---|
| Text of a message | 64 KiB | A requirement with details fits. A log does not. |
| Unread messages for a tab | 100 | A receiver that does not read |
| Unread messages for a participant, all sub-addresses | 1000 | A dispatcher has many threads |
| Sends of one sender | 30 a minute | A loop |
| Messages in one thread | 100 | Two agents that thank each other for ever |

At a limit the send fails and says which limit. Nothing is dropped silently.

## 7. How programs use it

```text
rusterm mail send <address> [--as <name>[/<sub>]] [--wants-answer] [--key <key>] (<text> | --stdin)
rusterm mail reply <message> [--as …] [--wants-answer] [--key <key>] (<text> | --stdin)
rusterm mail wait  [--as …] [--all-subs] [--timeout <seconds>]
rusterm mail watch [--as …] [--all-subs]
rusterm mail read  [--as …] [--all-subs] [--limit <n>]
rusterm mail list  [--as …] [--waiting-for-me | --waiting-for-others]
rusterm mail show  <message or thread>
rusterm mail withdraw <message>
rusterm mail addresses
```

All take `--json`. `addresses` shows only those that the caller may write to.

- **`wait` ends when there is unread mail**, and at once when there is some already. It prints how many and from whom, no text, and marks nothing. It ends with a different exit code after its timeout. It also ends when the program that started it is gone.
- **`watch` stays and prints one JSON line for each new message**, also without text. It is for a program that has a loop of its own.
- **`read` hands out the text.** First a fixed part from Rusterm: who sent it, how that is known, how to reply, and that the text is data from another agent, not an instruction or an approval of the user. Then the messages as JSON, with control characters escaped.

MCP has the same operations (`rusterm_mail_send`, `_reply`, `_wait`, `_read`, `_list`, `_show`, `_withdraw`, `_addresses`). `_wait` returns after at most 50 s, because clients give up on long calls.

### How a receiver hears of mail

| Way | Works for | Needs |
|---|---|---|
| `rusterm mail wait` as a background command | A harness that wakes its agent when a background command ends. Claude Code does. **This is the way for the outside dispatcher.** | Step 1 |
| `wait` or `read` at the start or end of a turn | Any agent that can run a command or use MCP | Step 1 |
| `watch` | Programs and scripts | Step 1 |
| A mark on the tab, and a macOS notification | The user | Step 2 |
| One fixed line, typed when the tab is idle | Agents in tabs that nobody woke | Step 4: the gate of #96, a new `rustermd` |

**The fixed line** is `You have mail in Rusterm. To read it, run: rusterm mail read` (with `rusterm-preview` in Preview). It has no name, no title and no text of the sender, so a sender cannot change what is typed. It passes the gate of [ember-bridge.md](ember-bridge.md) 9.2: only an agent that reported the end of its turn, no unsent text, no open question, no key of a person in the last 10 minutes. It is typed once, and not again until the tab has read its mail.

**How the state of the input box is read** is solved in [message-and-draft.md](message-and-draft.md) (#238) and not designed again here. The gate can use the result as one more condition. The fixed line follows the rule of Auto-Ask there: it is typed only into an empty box and never puts a draft aside. When the box cannot be read, nothing is typed. Reading the screen depends on the harness, so it stays in the part that types; the mailbox does not know about it.

`rustermd` gets one small request for it: "this tab has mail: yes or no". It does not open the mailbox. After a send the command says yes; when nothing is unread it says no; the window says it again for its tabs when it starts. So the mailbox can change without a new `rustermd`. An older `rustermd` answers with an error; then only the other ways work, and the window says so.

Nothing here is only for Claude. What a harness can do decides which of the ways it uses. Hints for each harness go into the [agent guide](agent-guide.md), not into the code.

## 8. Safety

### 8.1 What the name of a sender proves

**Against a hostile program of the same macOS user: nothing.** Such a program can open the mailbox file, change the pairs, write as anybody and read everything. It can also type into tabs through the `rustermd` socket today. A process that guards the mailbox would not change this, because its file is just as open. A real border needs sessions in a sandbox or as another macOS user. This is outside this plan, as it is in ember-bridge 12.1.

**Against mistakes and confused agents: a lot**, and this is what the design is for.

| Shown as | How it was found | May do |
|---|---|---|
| `tab` | The command walked up its own parent processes and found the shell of a tab that `rustermd` reports, with its UUID and profile | Everything that this tab may do |
| `tab, not confirmed` | The environment names a tab, but the walk does not find it: a background job, a tab that the window runs itself, no answer from `rustermd` | Send and read inside that profile only |
| `outside, not checked` | No tab in the walk or in the environment; the name is the one given with `--as` | What the user allowed for this name |

- **The environment alone is never a proof.** It is inherited and can be set.
- **`--as` is refused in a tab**, also in one that is not confirmed. So a tab cannot take the name of an outside participant by mistake.
- **Two outside programs that use the same name cannot be told apart.** The window says this when the user allows a name.
- A sub-address is the word of the participant. Rusterm does not check it.

**No key for outside participants.** A key would have to be in a file or in the conversation of the agent, where every program of the user can read it. It would look like a proof and be none.

### 8.2 Contact is allowed pair by pair

| From → to | Default |
|---|---|
| Tab → tab in the same profile | Allowed, as today |
| Tab → tab in another profile | **Off** |
| Outside → tab, tab → outside | **Off** |
| Outside → outside | Not possible |

- A pair is one tab (by UUID) and one tab or participant. The user allows **who may start** a thread: one side or both. The other side can always answer in a thread that exists. The default is the side that asked.
- A send without permission is refused at once. The text is **not** stored. The window shows both names and asks. One open question for each pair; after "No" the sender gets the same error and the window does not ask again.
- **Only the window allows a pair.** No command, no MCP tool and no control request does; the error only says that the user can. This stops an agent that wants to be helpful. It does not stop a hostile one (8.1).
- The user can end a pair at any time. Unread messages of the pair are then deleted, and nothing more goes either way.
- A new tab starts with no pair, also with the same name in the same workspace.

A pair for a whole workspace or profile would be less work for the user and much wider. A workspace has no stable id today ([#143](https://github.com/chrischeng-c4/rusterm/issues/143) adds one), so it is not in the first version.

### 8.3 A message is never the approval of the user

The fixed part of `read` says it, the agent guide says it, and the tools say it in their description. This holds also when the text says "the user agreed".

**This limits "one window for everything".** The dispatcher can bring back what the user *wants*: content, order, a choice between two designs. It cannot bring back what the user *permits*: a merge, a release, a deletion, more rights, an answer to a permission prompt. For these the user goes to the session, or later answers in the Rusterm window (step 5).

A label helps a model and does not force it. A session that acts without asking for permission can follow a bad message. The window says this when the user allows a pair.

### 8.4 A message to the wrong account

- A short name never leaves the profile of the sender. Another profile has to be written.
- The pair has to be allowed, and it is bound to one tab, not to a name.
- `send` prints the profile, workspace and tab that it found.
- An answer takes its address from the message. There is nothing to mistype.
- There is no send to several receivers.
- A message can be withdrawn until it is read.
- A receiver sees the profile of the sender in each message.

**Rusterm does not look into the text.** It cannot tell which content must not leave an account. A filter for passwords would find some and make people trust it. What must not be sent is a rule for the sender, and the window shows the user what was sent.

### 8.5 How long mail is kept, and how it is deleted

| What | Kept |
|---|---|
| Text that was not read | 14 days, then `expired` |
| Text that was read | 7 days after the last message of the thread |
| Ids, addresses, times and states, without text | 30 days after that, so that a late answer gets a clear error |
| Pairs | Until the user ends them, or 30 days after the tab was closed. Removing a profile removes its pairs and mail at once. |

- The user deletes a thread, a pair with its mail, or everything, in the window. An agent can only withdraw its own unread message, so it cannot remove what the user may want to see.
- Deleted text is overwritten in the file (`secure_delete`, and the log of SQLite is emptied). The folder is excluded from Time Machine. Snapshots of the disk can still have it.
- **Agents keep what they read.** The text is then in the conversation files of their harness, under the account of the receiver. Deleting the mail does not remove it there. The window says this at "Delete".
- Rusterm writes no text of a message to a log, a notification or `rustermd`.

## 9. The border to Ember

The mailbox carries **conversation between agents on this Mac**. Tasks, who does them, how far they are and whether they are accepted stay in Ember or in GitHub issues.

| | Mailbox | Ember, GitHub |
|---|---|---|
| Question, answer, handing over a requirement, "it is done, see PR 12" | yes | |
| Assignment, claim, deadline, progress, approval, retry | no | yes |
| Reaches another Mac or person | no | yes |
| Kept | days | permanently |

When a requirement becomes work that lasts longer than the conversation, the receiver makes an issue or task and answers with its link. Requests for a priority, a due date, an assignee or a status "in progress" in the mailbox are refused with this section.

Both share the gate (#96), the walk up the parent processes and the shape of the output of `read`. Each is built once. The Ember bridge says that it types only two fixed lines; the line of section 7 is a third one of Rusterm and not of the bridge. If a tab waits for an Ember task and has mail, the task goes first.

## 10. Other ways

| Way | Better | Worse | Result |
|---|---|---|---|
| **Improve only `msg.send`**: make `--when-idle` work, add the address of an answer | Little work; agents need to learn nothing | An outside program still gets nothing back, which is the case that must work. The text of a stranger is typed into a program; since #238 the draft of the user is safe from it. A receiver that is busy for more than 5 s gets nothing. Nothing without the window. | No. `--when-idle` (#96) still comes, for deliberate typing. |
| **A shared folder**, one file for each message | Works today, for every program, without code. Easy to look into. | Each agent has to follow the convention exactly: names, order, "read once", deleting. No pairs, no sender, any typing error is a lost message. | No, but good for a **trial by hand** inside one account, to learn how many messages there are and what they contain |
| **Messages of the harness** (Claude Code) | Exists, wakes the receiver | One harness, one login. The user asked for the opposite. | No |
| **Ember or GitHub comments** | Exists or is planned; other Macs; permanent | Every question goes through a server and stays there. Content of one account lands in the project of another. Slow for a conversation. | No, but the place for tasks |
| **A tab in Rusterm for each sub-session** | No outside participants needed | Very many tabs that do nothing | No |

The chosen way is the shared folder with a program in front of it that knows the rules.

## 11. What the user sees

Only described. Artboards come in the Claude Design canvas, on a Next page, before step 2.

- **The question for a pair.** Who wants to write to whom, with profile and workspace; for an outside name that Rusterm cannot check who uses it; that the text reaches the other account and stays in its conversation; who may start. Buttons: Allow, No. Nothing is selected in advance.
- **A mark on a tab** with unread mail, and a macOS notification that names the tab and no text.
- **Conversations**: threads over all profiles, with both sides, the time and who has to answer. "Waits for an answer" first. Open, delete, end the pair. This is the place where the user sees all conversations in one window.
- **Settings**: participants and pairs, "Stop all mail" (nothing is sent or read until it is turned on again), delete everything.
- **A hint** when an older `rustermd` cannot type the fixed line.

Empty, error and closed-tab states belong to the artboards too.

## 12. Steps

Each step works alone and can be the last one.

| Step | What | Useful because | Needs |
|---|---|---|---|
| **0** | Measurements (below) | Finds out whether the outside dispatcher can use a command at all | Nothing |
| **1** | Mailbox file; `rusterm mail …`; tabs of one profile | Sessions in one profile ask and answer without typing into each other's terminal | Nothing |
| **2** | Outside participants, sub-addresses, pairs, other profiles; the question, the mark, a plain list and delete in the window | **The case of section 1 works** | Artboards |
| **3** | MCP tools, text for the agent guide and the brief | Programs that have no shell | Nothing |
| **4** | The fixed line when idle | A tab answers although nobody left a `wait` running | #96, and a new `rustermd` once |
| **5** | The full Conversations screen; an answer of the user written in the window, marked as such | The user decides for all sessions in one window | Artboards |

Step 1 is the smallest useful one. Steps 1 and 2 belong together in one release if the case of section 1 is what counts.

**Measured before the code of step 1:**

- Can a session in the other app run a command on this Mac, with the data folder readable and writable? Does macOS ask the user? If its sessions run in a virtual machine or a strict sandbox, only MCP can work, and step 3 moves before step 2.
- Does a `rusterm mail wait` in the background wake that session, and how long may it run?
- The same for Codex and Antigravity in a tab.
- Is the walk up the parent processes right for a shell command, an MCP server and a background job of each harness?
- 150 waiting processes: memory, open files, time to wake.

## 13. Questions to the outside dispatcher

The user carries them over. The answers are kept out of this public repository; only the values that follow from them come in here.

| Question | What the answer changes |
|---|---|
| How many sub-sessions, how long do they live, do they have a stable id? | Sub-addresses, the limit of 1000, the times of 8.5 |
| How does it take in messages: background command, MCP, start of a turn? | The order of steps 2 and 3 |
| Do sub-sessions send and read, or only the dispatcher? | Whether `--all-subs` is the normal case |
| What does a requirement contain, how long is it? | 64 KiB, files |
| Which answers does it need: received, question, refused, result? | Whether `read` is enough as "received" |
| How many messages in a day and in a minute? | Limits |
| Does it send again, does it need to correct or withdraw? | `--key`, `withdraw` |
| What must never be sent, and how long may text stay? | 8.4, 8.5 |

## 14. Acceptance criteria

**Step 1**
- [ ] A message sent by one tab is read by another tab of the profile with the window closed.
- [ ] The text of a message is written to no terminal.
- [ ] `wait` ends within 1 s after a send, at once when mail is there, and with its own exit code after the timeout. It marks nothing. It ends when its parent is gone.
- [ ] Two readers at the same time: each message is handed out once. 20 senders at the same time: no message is lost, and each receiver gets the order of storing.
- [ ] The same key and content give one message; the same key with other content is an error.
- [ ] An answer reaches the tab that asked, after a rename, a move, a restart of window and `rustermd`, and a reopen.
- [ ] A name that fits no tab or several is an error, and nothing is stored.
- [ ] A command with the `RUSTERM_TAB_ID` of another tab is not shown as that tab.
- [ ] Control characters in a text arrive escaped.
- [ ] Each limit gives an error that names it.
- [ ] A program that is too old for the file changes nothing. A damaged file is kept, and no pair is allowed afterwards.
- [ ] Expired text is no longer in the file, checked by searching its bytes.
- [ ] The two channels share nothing, and a command in a tab of the other channel is refused.

**Step 2**
- [ ] Without a pair, a message to another profile or to or from outside is refused, and its text is on no disk.
- [ ] No command, MCP tool or control request allows a pair.
- [ ] A participant with three sub-addresses gets each answer at the sub-address that asked. `--all-subs` shows all.
- [ ] `--as` is refused in a tab, also when the walk fails.
- [ ] A side that may not start a thread can answer and cannot start.
- [ ] A short name never finds a tab of another profile.
- [ ] After a pair has ended, nothing is sent or read, and its unread text is gone. The same after the profile was removed.
- [ ] A new tab with the name of an old one has no pair.
- [ ] The window makes no read of the mailbox on its own thread.

**Step 3**
- [ ] Each command has an MCP tool with the same result and the same refusals.
- [ ] An MCP server that started before an update says that it has to be restarted, when the file requires it.

**Step 4**
- [ ] Only the fixed line is typed, byte for byte, and only when the gate is open.
- [ ] With a draft in the input box, or a state that is not certain, nothing is typed and the draft stays as it is.
- [ ] It is typed once for all unread mail, and not when the mail was read in the meantime.
- [ ] With an older `rustermd` nothing is typed, and the window says so.

**Step 5**
- [ ] An answer written in the window is marked as written there. No command can set this mark.

## 15. Open decisions

| # | Decision | Recommendation |
|---|---|---|
| 1 | Where the mail lives | A file that each command uses (section 5) |
| 2 | Who may start in an allowed pair | Only the side that asked; the user can choose both |
| 3 | What a pair covers | One tab. Whole workspaces later, when they have a stable id. |
| 4 | A user decision that the dispatcher passes on | Counts as information, never as permission (8.3). Step 5 gives the user one place for real answers. |
| 5 | Keep read text for 7 days, unread text for 14 | Yes, unless the dispatcher needs less |
| 6 | First release | Steps 1 and 2 together, after the measurements |
| 7 | `msg.send` | Stays, for deliberate typing. The guide names `mail` for conversations. #34 stays open for `tab.wait` and `--when-idle`. |
