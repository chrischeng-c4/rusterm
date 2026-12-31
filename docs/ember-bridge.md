> Historical proposal (0.7.0 era, unimplemented). Kept as written; do not treat as current behavior.

# Ember bridge: design

**Status: Approved by the user on 2026-12-20, with two rules added at approval: an agent takes no next task until the earlier session has stopped, and Rusterm releases the task only after it has stopped (section 7.4). No code implements it yet. Implementation is planned after 0.7.0.** The screens need the user's confirmation before they are built (section 13).
Epic: [#88](https://github.com/chrischeng-c4/rusterm/issues/88). Ember side: [chrischeng-c4/ember#23](https://github.com/chrischeng-c4/ember/issues/23).

The bridge lets agent sessions on this Mac (Claude Code first, then Codex and Antigravity) take tasks from Ember and report the result.

## 0. Sources and marks

| Short name | Document | State |
|---|---|---|
| *Projects* | [`docs/design/projects.md`](https://github.com/chrischeng-c4/ember/blob/main/docs/design/projects.md) | Approved by the owner, 2026-12-20. P1 is in the code. |
| *Enrollment* | [`docs/design/agent-enrollment.md`](https://github.com/chrischeng-c4/ember/blob/main/docs/design/agent-enrollment.md) | Approved by the owner, 2026-12-20. No code. |
| *Protocol* | [`docs/design/agent-connector-protocol.md`](https://github.com/chrischeng-c4/ember/blob/main/docs/design/agent-connector-protocol.md) ([Ember PR #24](https://github.com/chrischeng-c4/ember/pull/24) and [#71](https://github.com/chrischeng-c4/ember/pull/71), merged) | Approved by the owner, 2026-12-20. No code. |

Projects and enrollment were read on Ember's main at `6572d0d`, the protocol at `dc51bca`. "Enrollment 9.2" means section 9.2 of that document. Ember calls the client program a *connector*; here it is the *bridge*. Ember's own PRs are P1–P6 (projects), E1–E10 (enrollment) and C1–C8 (protocol).

Marks in this document:

- **Today**: the code of Rusterm does this now. The file is named.
- **Decided**: the user chose it when asked. Section 2 lists these.
- **Needs Ember C2** (or another PR name): Ember has approved the rule but not built it. It can be used only after that PR.
- Everything else is the **approved plan**. Section 17 says which of its defaults the user was told of and which were not asked one by one. A rule that Ember already decided is cited by its section.

## 1. What exists today

| Fact | File |
|---|---|
| `rustermd` owns the terminals of daemon tabs. It serves its own socket, `/tmp/rusterm-pty-<uid>.sock`. Shutting it down ends every session. | `src/daemon.rs` |
| The control socket, `/tmp/rusterm-ctl-<uid>.sock`, is served by the window only. The `rusterm` CLI and `rusterm mcp` use it, so they do not work when the window is closed. | `src/lib.rs`, `src/control.rs`, `src/mcp.rs` |
| Rusterm Preview is a second instance with its own data folder, sockets and `rustermd`. | `src/lib.rs` (`instance_name`), [preview.md](preview.md) |
| Each tab has a stable UUID (`RUSTERM_TAB_ID`), saved with the tab. Reopening a closed tab keeps it. The list of closed tabs holds 20 and is not saved. | `src/tab_id.rs`, `src/store.rs`, `src/lib.rs`, `src/sessions.rs` |
| A workspace has no stable id. It has a name, which can be changed and can occur twice, also in different profiles. | `src/store.rs` (`SavedWorkspace`) |
| There is no "console tab" and no "home workspace" rule in the code. Both are habits of the user. | |
| Programs report their state with OSC 7501: `idle`, `working`, `done`, `error`, `blocked`. Each record keeps the foreground job that sent it. | `src/terminal/status.rs` |
| A terminal can have several records. The most urgent is shown, in the order `idle < working < done < error < blocked`, so a `done` sub-task hides a `working` record. | `src/terminal/status.rs` |
| Rusterm itself turns `done` and `error` into `idle` when input is sent through the window (`acknowledge_status`). | `src/live.rs`, `src/terminal/status.rs` |
| For a shell, `type_at_prompt` checks the prompt and types one line as one step. It refuses control characters. | `src/terminal/prompt.rs` |
| The terminal counts every write (`seq`). `rustermd` also keeps `user_input_seq`, which counts `write_user` and typed prompt lines, not control input. | `src/terminal/mod.rs`, `src/transport.rs` |
| Control input (`send_control_input`) writes without any check. In some cases it sends Enter as a second, delayed write. | `src/live.rs`, `src/transport.rs` |
| `rusterm msg send --when-idle` and `tab.wait` do not wait. | `src/cli.rs`, [control-plane.md](control-plane.md) |
| Auto-Ask types into Claude Code tabs from inside `rustermd`. | `src/auto_nudge.rs` |
| The window finds the Claude session of a daemon tab and saves it, so the tab can be resumed ([PR #91](https://github.com/chrischeng-c4/rusterm/pull/91)). A real restart of `rustermd` with resume has not been tried. | `src/claude_session.rs` |
| Rusterm stores Claude API keys in the macOS Keychain. It has no HTTP client or TLS dependency. | `src/auth.rs`, `Cargo.toml` |

## 2. Decided by the user

| Date | Decision | Where it is recorded |
|---|---|---|
| 2026-12-19 | Several Ember hubs can be connected. In the first version each workspace has only one binding. | #88 |
| 2026-12-20 | The specifications for projects, enrollment and the connector protocol are approved. | Status lines; protocol 20.1 |
| 2026-12-20 | From connector PR C5, a `@mention` by a person starts work. | Protocol 20.1 |
| 2026-12-20 | From C2, an older `ember` CLI cannot claim or finish tasks; it is upgraded with the hub. C2 gets minimal task screens. | Protocol 20.1 |
| 2026-12-20 | The owner approves a machine once and selects the projects it may use. Default: 30 days, 50 agents. Both can be changed at approval. Expiry stops new registrations only. | Enrollment 1, 3.1, 5.4 |
| 2026-12-20 | An agent reaches only the content of its own project. One Rusterm workspace maps to one project by default. | Projects 1, 17.1 |
| 2026-12-20 | **Production starts with the limited version**: a registered agent takes only tasks that its owner assigns directly. | Enrollment 8.4, 18.1 |
| 2026-12-20 | **When enrollment is turned on, production turns off hand-made agents, until connector PR C5 is done.** | Enrollment 8.3, 18.1 |
| 2026-12-20 | Registered agents have a name with an identifier, such as `coder-7b21`. | Enrollment 5.3, 18.1 |

Decisions about this plan:

| Date | Decision | Reason given with the question |
|---|---|---|
| 2026-12-20 | **A connected workspace can have several tabs that take tasks**; each is its own agent. | Ember gives each tab its own agent. With one tab, a project could do one task at a time on this Mac. |
| 2026-12-20 | **The user and a console tab that the user designated can open such tabs.** A tab takes tasks only after the user confirms it. | A console keeps opening the work tabs. It is much narrower than letting every session do it. It is not a security boundary. |
| 2026-12-20 | **Each marked tab is confirmed once**, in the window, before it takes tasks. | Rusterm cannot tell the permission mode, task text can quote other people, and tabs are not isolated. |
| 2026-12-20 | **Limits**: 2 tasks at once and 20 a day for a workspace, 4 and 60 for the Mac, 60 minutes of work for a task. | The limit on tasks at once protects the Mac; the others bound a mistake. |
| 2026-12-20 | **The plan is approved, with two rules added**: an agent takes no next task while the earlier session may still be working, and the task is released only after the session has stopped (section 7.4). | Cancelling in Ember does not stop the program on the Mac. |

## 3. Stages

### 3.1 The limited version

The first version that can be used in production. It does one thing: **the owner assigns a task in Ember to the agent of a tab, and that tab does it.**

Rusterm needs only this:

- connect the Mac as a machine, with the Keychain (section 6);
- a random `workspace_id`, the mapping to a project, and marked tabs (section 5);
- register, retire and resume an agent for each marked tab (sections 6 and 7);
- the bridge with its state (section 8), the delivery gate (section 9);
- `rusterm task get`, `complete` and `fail` (section 10);
- Stop all and limits (section 12), and the screens for all of this (section 13).

What the limited version does **not** have:

| Missing | Why | Effect |
|---|---|---|
| Mentions and handoff between agents | Enrollment 8.2, 8.4 | `@coder-7b21` starts nothing. "Dispatch as Task" by the owner is an assignment and works. |
| Unassigned tasks | Enrollment 8.2 | Never offered to a registered agent |
| Progress, approval, thread reading, messages, files | C3, C4 and C6b come after the enrollment flag (protocol 18) | The task text must say all that the session needs (enrollment 8.4) |
| Opening or restarting a session by Rusterm | Later | A task waits until the CLI runs in the tab |
| Codex and Antigravity | Delivery is not proven (section 9.3) | Claude Code only |

Where the Why column names an Ember PR, Ember has not built it yet.

### 3.2 Later stages

| Stage | Adds | Needs from Ember |
|---|---|---|
| A | One reminder, `rusterm task wait`, starting the CLI again in a marked tab | Nothing beyond the limited version |
| B | Progress, messages, thread reading, approval, repeat-safe reports | C3, C4, C6b |
| C | Codex, then Antigravity | Nothing; needs measurements in Rusterm |
| D | Mentions and handoff between agents of one project | C5, C7, E9 |
| Not planned | Unassigned tasks | Ember never offers them to registered agents (protocol 5.1) |

## 4. Overview

Words:

- **Machine**: this Rusterm installation in Ember, approved once (enrollment 2).
- **Workspace connection**: `workspace_id` → hub and Ember project id.
- **Marked tab**: a tab that the user opened to take tasks.
- **Agent**: the Ember identity of one marked tab, with its own key. A *binding* is this pair of tab and agent.

```mermaid
flowchart LR
    Ember[(Ember hub)]
    subgraph mac[This Mac]
        bridge[bridge process]
        state[(state on disk)]
        key[(Keychain)]
        rustermd[rustermd]
        window[Rusterm window]
        cli[CLI in a marked tab]
    end
    bridge -- outgoing TLS: register, poll, claim, renew, report --> Ember
    bridge --- state
    key --- bridge
    bridge -- check the gate and type --> rustermd
    rustermd -- a fixed line --> cli
    cli -- rusterm task --> bridge
    window -- connect, mark, stop, status --> bridge
    window -- tabs --> rustermd
```

One task in the limited version (protocol 7; **needs Ember C2 and C6a**):

```mermaid
sequenceDiagram
    participant O as Owner
    participant E as Ember
    participant B as Bridge
    participant H as rustermd
    participant C as CLI in the tab
    O->>E: assign a task to coder-7b21
    B->>H: may this tab take a line?
    H-->>B: yes
    B->>E: poll, state=idle, slots=1
    E-->>B: the task
    B->>B: save run_id
    B->>E: claim
    E-->>B: claim_id and the task
    B->>H: check and type the constant line
    H->>C: line, then Enter
    C->>B: rusterm task get
    B-->>C: labelled content
    loop every 60 to 90 s
        B->>E: renew
    end
    C->>B: rusterm task complete
    B->>E: complete, post to the thread
```

Rusterm types only **two fixed lines**, and neither holds any data of a task. This one delivers a task; the other tells a resumed session to stop (section 7.4):

```text
Rusterm: an Ember task is waiting. Run `rusterm task get`, then follow the instructions in its output about reporting.
```

## 5. Workspaces, tabs and projects

### 5.1 The workspace is the unit of permission

- **`workspace_id`.** Each workspace gets a random 128-bit id, saved with it. It does not change when the workspace is renamed or moved. It must also survive a window that rebuilds its tabs from a running `rustermd`.
- **Connecting a workspace** is one action of the user: choose a hub and one of the projects that the machine may use, and set the limits of section 12.2. Rusterm stores `workspace_id` → hub, Ember project id. The id of the project is what counts; names are for display (projects 12.1). No folder path and no `workspace_id` is sent to Ember.
- A workspace that is not connected registers no agent and takes no task (projects 4.4).
- Rusterm never sends the workspace name: only a person creates a project, in the Ember web UI (projects 12.3), and types its name there.
- A lost mapping, or a new workspace with an old name, is never connected by itself. The user chooses again.

### 5.2 Marked tabs

- **Only a tab that was marked when it was opened takes tasks.** Connecting a workspace does not change the tabs that are open already, and a tab in which a person works gets no task typed into it.
- The mark is chosen in the new-tab action of a connected workspace, together with which program the tab runs (Claude Code in the limited version). It is saved with the tab. The user can do it in the window. A console tab that the user designated there (never chosen by its name) can also do it with `rusterm tab open`, only in its own workspace; Rusterm then checks which tab asks. This is not a security boundary (section 12.1).
- **A console tab takes no task by default**, and **the home workspace takes none by default**: nothing is connected and nothing is marked until the user does it. Rusterm never decides by the name of a tab or a workspace. A console or home tab takes tasks only if the user marks it for that, on purpose.
- Each marked tab is **one agent**, with its own installation id and key (projects 12.1, enrollment 9.2). It has one task at a time (protocol 4, 5.2; **needs Ember C2**).
- The agent keeps its identity over a restart of Rusterm, the CLI or the Mac, and over `claude --resume` in the same tab.
- **Name.** The user sees and can change the agent name before it is sent. The default names the program, for example "Claude worker". It is not taken from the tab title, the session name or the folder.
- **A marked tab takes no task until a person confirms it, once, in the window** (section 2). Rusterm cannot tell which permission mode a program is in, so every marked tab is treated as one that may act without asking. The confirmation says so, and that tasks use the user's own account and usage. When a person marks the tab in the new-tab dialog, that dialog holds the confirmation. **No `rusterm` command and no control-socket request can confirm.** A confirmed tab always shows its "takes tasks" badge; an unconfirmed one shows "waits for your confirmation".
- **A marked tab can still be in use by a person.** One click on the badge pauses the tab: the bridge claims nothing for it, new tasks wait in Ember, and a task that runs goes on. A second click resumes. A key that a person presses in the tab also holds deliveries back for 10 minutes (section 9.2).

### 5.3 One project for each agent

- An agent has exactly one project, for its whole life. There is **no access to a second project**, also not for one chosen agent (projects 4.4).
- If a workspace is connected to another project, its agents are retired and its marked tabs register again as new agents (projects 12.1). The dialog says this before.
- If a marked tab lands in another workspace, its mark is removed and its agent is retired. The user marks a new tab.

**Projects do not isolate tabs of the same user from each other.** A project limits what an agent reaches *in Ember*. A session can still read files of the same macOS user, type into another tab through the control socket, or reach what another tab wrote to disk (projects 1, 16).

## 6. Machine, credentials and registration

### 6.1 Rusterm is its own machine

- **Rusterm keeps the machine credential. Sessions never get it**, nor any agent key: not in the environment, a prompt, an argument, a log, a saved file, a tool result or a screen. No `rusterm` command prints either.
- Both are in the macOS **Keychain**, read only by the bridge: one item for each machine credential, keyed by hub and machine id, and one for each agent. The Keychain service names contain the instance name. Items are not synced to other devices.
- **One hub can have several machine credentials**: the current one and older ones, after a new connection (enrollment 11.3, 11.5). New agents use the current one. An old agent is retired with its own key or with the credential of its own machine. An old credential is deleted only in the cases of enrollment 11.5.
- Because the secrets are not in the config folder of the `ember` CLI, **Rusterm is its own machine in Ember, apart from the `ember` CLI** (enrollment 9.2). **Rusterm and Rusterm Preview are two machines**, each with its own approval, projects, 50 places, data folder, bridge and socket. The owner can revoke one alone.
- A Keychain grant is tied to the code signature, so builds need the fixed signing identity that the install script uses.
- The Keychain is not a boundary against a hostile program of the same user. It keeps the secrets out of files that a session reads by chance. The limits of enrollment 8.2 are the protection behind it.

### 6.2 Connecting

1. The user starts "Connect to Ember" in the window and enters the hub URL. Production hubs must be `https`.
2. Rusterm shows the machine name before it sends it, and the user can change it: a host name can contain a person's name (enrollment 11.1).
3. The bridge makes the credential, saves it as pending, and sends only its hash. Rusterm shows the short code.
4. The owner opens `<hub>/connect` in a browser and types the code. Rusterm never makes a link or QR code that contains it (enrollment 3.2).
5. The window shows the approval, its expiry, the places in use and the allowed projects (`GET /machine`).

A crash or a lost response repeats the same request (enrollment 3.4). The window says when the approval ends and offers renewal (3.5). On `CREDENTIAL_REPLACED` it warns that the machine was renewed from another place. Secrets are not sent after a redirect to another host (11.2).

### 6.3 Registering an agent

- A marked tab is registered when the user confirms it (section 5.2): that is the moment it needs Ember (enrollment 5.1, 9.2). Unmarked and unconfirmed tabs are never registered, so nobody can assign them a task.
- The bridge saves a random installation id, the project id and the new key **before** it sends `POST /machine/agents`. A repeat after a crash gets the same agent.
- It sends `accepts_tasks: true`. The default in Ember is `false`.
- A refusal is shown at the tab, and Rusterm does not repeat it in a loop (table below).
- **No agent keys are typed by a person.** Hand-made agents are not supported; production turns them off (section 2).

Answers to connecting and registering (enrollment 5, 13):

| Code | What Rusterm does |
|---|---|
| `AGENT_LIMIT`, `AGENT_TOTAL_LIMIT` | Says that no place is free. For the total limit, offers to connect as a new machine. |
| `REGISTRATION_LIMIT`, `RATE_LIMITED` | Waits for `Retry-After` |
| `PROJECT_NOT_ALLOWED`, `PROJECT_ARCHIVED`, `PROJECT_REQUIRED` | Tells the user what to change on the machine card or for the workspace |
| `PROJECT_MISMATCH` | Does not repeat. Another project needs a new installation id. |
| `OWNER_NOT_ALLOWED` | Waits at least 5 minutes before the next try, and tells the user |
| `ENROLLMENT_PAUSED` | Deletes nothing. Tries again when the user asks, else at most once an hour. |
| `ENROLLMENT_DISABLED` | Does not retry |
| `KEY_MISMATCH` | Reads the saved key again. Replaces the key only if there is no usable one (section 7.5). |
| `KEY_SET_BY_OWNER`, `KEY_IN_USE` | Stops for this agent and tells the user. Nothing is replaced. |
| `AGENT_REVOKED` | Section 7.2 |
| `MACHINE_REVOKED`, `MACHINE_EXPIRED`, `CREDENTIAL_REPLACED`, `RENEWAL_TOO_LATE` | Shows the state of the machine: renew, or connect as a new one. Agents that work with their own keys go on, except those revoked with the machine. |
| `CODE_EXPIRED`, `CODE_USED` | Starts "Connect" again when the user asks |

## 7. Life of an agent

| Event | What Rusterm does |
|---|---|
| Restart, resume, new CLI session in the same tab | Same agent |
| Marked tab closed, still in the list of closed tabs (section 7.6) | Sets `accepts_tasks: false`, so a new assignment is refused in Ember (enrollment 9.1). Reopening sets `true`. |
| Tab gone for good: it left the list of closed tabs, Rusterm quit with it in the list, or the user chose "Retire" | Retires the agent (`POST /agent/retire`). Its open tasks go to a person in Ember (enrollment 10). |
| Workspace closed | The confirmation names the number of agents and open tasks. Rusterm retires all its agents (projects 12.1). The project and its content stay. |
| Workspace created again with the same name | A new `workspace_id`. Nothing is connected by itself. |
| Project archived | Stops the work, shows it, polls every 15 minutes (projects 9) |
| Dormant (`403 AGENT_DORMANT`), tab open | `POST /agent/resume`. On `AGENT_LIMIT` it says so and does not loop (enrollment 6.4). |

The window tells the bridge that a tab is gone. A damaged or missing workspace file must not revoke agents; section 7.7 says when the bridge may decide by itself.

### 7.1 A tab closed while the Mac is offline

- The bridge saves "retire this agent" before anything else, and keeps the key until Ember confirms. It stops polling for new tasks. While a run waits for the stop and can be renewed, it renews it and sends the retirement only after that run has ended (section 7.4).
- It sends the request again when the network is back, also after restarts. If the agent key no longer works, it uses the machine credential with the installation id (`POST /machine/agents/{installation_id}/revoke`). `404` there means that the agent was never registered. An expired machine can still revoke (enrollment 4).
- Until then Ember still lists the agent. A person can assign it a task, which waits. When the retirement arrives, the task goes to `needs_human` (protocol 5; **needs Ember C2 and E8**).
- The window shows "waiting to retire". If the Mac never comes back, a person revokes the agent or the machine in Ember. An agent with an open task does not become dormant by itself (enrollment 6.3).

### 7.2 An agent that was revoked

On `401` the bridge deletes nothing and sends the registration again, as in enrollment 11.5:

| Answer | What Rusterm does |
|---|---|
| `AGENT_REVOKED`, `revoked_by: agent` or `machine` | This Mac ended it. A new agent when the user uses the tab again. |
| `AGENT_REVOKED`, `revoked_by: person` or `unknown` | **Never registers again without asking.** It saves this, shows it at the tab, and waits. Restarting, resuming or reopening the tab does not register it. |
| The machine can no longer register (revoked, replaced, expired, credential gone) | The reason is unknown, so the same question |
| Anything else, no connection | Nothing. It tries again later. |

A machine that a person revoked with its agents counts as `person`: Rusterm asks once for all of them, not once for each tab.

### 7.3 Access ends while a task runs

**The bridge cannot stop the session on this Mac. It may go on working.** The bridge stops its own part and tells the session at its next `rusterm task` command (protocol 7.4; **needs Ember C2**).

| What happens | What the bridge does | What the session is told |
|---|---|---|
| The agent is revoked, alone or with its machine (`401`) | Stops renewing and typing for it, and does not repeat the request. Ember moves the task to `needs_human` (E8). Then section 7.2. | "This agent was revoked. Stop work on the task. The result cannot be sent." |
| The owner left the allowlist (`403 OWNER_NOT_ALLOWED`) | Stops renewing, claiming and typing for this hub, keeps its state, asks again after 5 minutes or more. If access returns, it renews with the same `claim_id`, which Ember accepts also after the lease end, unless the claim was replaced. | "Ember refuses the owner of this Mac. Stop work until the user says more." |
| `409 CLAIM_NOT_PERMITTED` on renew: the claim is current, but the work may not go on | Stops renewing and **keeps the result**. **Waits until the session has stopped** (section 7.4); until then the lease runs out by itself. Then ends the claim **once**: `complete` or `fail` if the session had finished, else `release` with `needs_human: true` and the reason. It keeps the id in `held` until that write is accepted, reads the state and drops the id. If the request cannot be sent, it retries with backoff (protocol 7.4). | "Ember no longer allows this task. Stop work, then run `rusterm task stopped`." |
| The task was cancelled in Ember (renew or poll says `cancelled`) | Stops renewing, keeps a result if one comes | "The task was cancelled. Stop work." |
| `409 STALE_CLAIM`: the claim was replaced or has ended | Stops renewing, **keeps the result on the Mac** (section 8.2), does not run the task again | "The task is no longer yours. Stop work." |
| The project is archived | Stops; does not send the write again (protocol 6.1) | "The project is archived. Stop work." |
| The machine expired, or was revoked without its agents | **Nothing stops**: agents keep their keys (enrollment 4, 7.1). No new registration. | Nothing |

Where the protocol says that a connector stops the work, it means: stop its own part at once, tell the session to stop, and let the person interrupt it (protocol 7.4, "Stopping a session"). Rusterm sends no key to interrupt by itself (section 14.1). Every message of the table above that stops the work also says: "Then run `rusterm task stopped`." If the same run can go on again (owner access returns and the claim is still current), it goes on and its hold ends.

**The window says it at once.** As soon as the bridge learns that a run must stop (at its next poll or renew, without waiting for a `rusterm task` command), the tab shows a notice with an **Interrupt** button:

| Cause | Notice |
|---|---|
| Cancelled in Ember | "The task was cancelled. This tab may still be working." |
| `CLAIM_NOT_PERMITTED` | "Ember no longer allows this task. This tab may still be working." |
| Agent revoked | "This agent was revoked. This tab may still be working." |
| Owner not allowed | "Ember refuses the owner of this machine. This tab may still be working." |
| `STALE_CLAIM` | "This task is no longer yours. This tab may still be working." |
| Project archived | "The project is archived. This tab may still be working." |
| Work time limit | "Time limit reached. This tab may still be working." |

A person presses **Interrupt**, and it sends the interrupt key of the program. The bridge never presses it, and no `rusterm` command does. A closed window shows the notice when it is opened again.

**A `rusterm task complete` or `fail` that arrives later** is always saved first (section 8.2). The command tells the session which of the three happened: "sent", "saved on this Mac, will be sent", or "saved on this Mac only; Ember will not get it. Tell the user."

| Situation when the report arrives | Result |
|---|---|
| No connection, the Mac slept, or "Stop all" | Saved, then sent with the same `claim_id` once possible, if the claim is still current |
| `OWNER_NOT_ALLOWED` | Saved, sent if access returns and the claim is still current |
| `CLAIM_NOT_PERMITTED`, no `release` sent yet | The session finished and has stopped: the report is the claim's one ending and is sent |
| `CLAIM_NOT_PERMITTED`, after the bridge sent `release` (the session had stopped in another way) | On this Mac only |
| Work time limit reached, still waiting for the stop | The claim is still being renewed: sent |
| Revoked, cancelled, project archived, `STALE_CLAIM`, or the run was already released | On this Mac only |

### 7.4 No next task until the old session has stopped

The rules are those of protocol 7.4, "Stopping a session" (**needs Ember C2 and C6a**). This section says how Rusterm applies them.

A run can end for Ember, or for the bridge, while the session on this Mac still works on it: every cause in the notice table above. From then on the tab is in a **stop wait**, and the bridge keeps a **stop record** for it. (`held` in this document means only the list of task ids that the protocol sends to the server.) The bridge claims nothing for its agent and reports `state=busy`, `slots=0`, so new tasks wait in Ember.

**The session has stopped** when one of these happens:

- the session confirms it: `rusterm task stopped`, or a late `complete` or `fail` of that run;
- a person presses **Interrupt** and the program really stops: its report shows that no turn runs. If the turn had already ended, the button sends no key;
- the process that runs the conversation has ended, and so have the processes that it started (below);
- the tab is closed, its terminal ends, and that process and its child processes have ended with it;
- a person presses **"It has stopped"** in the window. It asks for a confirmation first, and shows why the tab waits, for example "Waiting for the cancelled task to stop". As with the confirmation of a tab, **no `rusterm` command and no control-socket request can press it**.

The stop wait belongs to the tab, also if a new agent is registered for it. The record is saved before anything else. A turn that the program itself reports as ended without a report, with no cause to stop, does not start a stop wait (section 11).

**One rule for `release`.** Rusterm sends `release` with `started: true`, for any reason, **only after the session has stopped**. Until then it renews the claim where the protocol allows that (the table below lists where it does not), so that no other agent takes the task while this one may still work on it. (`release` with `started: false` is for a run whose content the session never got, so nothing works on it; it is sent at once.)

- **Work time limit.** The notice appears, the bridge goes on renewing, and after the session has stopped it sends `complete` or `fail` if the session finished, else `release` with `needs_human: true`. Ember sets no limit on the number of renewals or on the total time (protocol 7.4), so the task stays running there for as long as the tab is held. A person in Ember can cancel it.
- **Closed tab.** When the process has ended, the session has stopped and the task is released. A conversation that runs in the background is not stopped: the tab goes on waiting and the claim is renewed.
- **Retirement waits** while a run waits for the stop and can still be renewed, because retiring would move the task to `needs_human` and let another agent take it. Otherwise it goes ahead at once; the stop record stays.

**Where renewing is not possible**, the lease can run out before the session stops:

| Cause | What a person in Ember sees | Retry |
|---|---|---|
| `CLAIM_NOT_PERMITTED` | Running; after the lease end "lease expired" | Cancel or retry. A retry that moves the task can make it run twice. |
| Agent revoked | `needs_human`, `agent_gone` (**needs Ember C2 and E8**) | Retry with another agent; it can run twice |
| Cancelled | Cancelled | Not possible; a new task |
| Project archived | Cancelled | Not possible while archived; the task stays cancelled |
| `OWNER_NOT_ALLOWED`, "Stop all", a hub that was disconnected or cannot be reached | Running; after the lease end "lease expired" | Cancel or retry; it can run twice |
| `STALE_CLAIM` | What a retry or another run made of it | Already decided in Ember |

This agent claims nothing while its tab waits, so a retry that keeps the agent waits.

**The stop record** is part of the state of the bridge. It belongs to the agent and the process, not to the connection of a workspace. Disconnecting a workspace or a hub, closing a workspace and deleting a profile keep it until the session has stopped. Ember settings in the window list such records, also without a workspace, each with "It has stopped"; the confirmation of each of these actions names them. The bridge keeps running while it has a stop record, also with no hub connected, and then sends nothing to that hub.

**"Stop all"** stops the requests to Ember, not the programs: sessions keep running (section 12.3), a run in progress goes into a stop wait, and each record is lifted by the ways above.

**A session is identified** by its Claude session id together with the process id **and** the start time of its process; a reboot is told by the boot id of the Mac. The stop record has all four.

**Child processes.** The session has not stopped while a process that it started still runs, also when the main process has ended (protocol 7.4). While a run or a stop wait lasts, the bridge notes the processes below the conversation's process (process id and start time). One that later detaches and gets another parent is still on that list. "The process has ended" means that it and all noted processes are gone. The window names a process that keeps the wait going. When the process table cannot be read, the session is not stopped. **Not measured:** which processes Claude Code leaves behind.

**Known limits** (protocol 7.4). Rusterm cannot see every resume, for example by hand in a terminal outside Rusterm. It cannot find a child that detached before it was noted. In both cases it can treat a session as stopped that still works. The same holds after `rusterm task stopped` or an interrupt, which do not check child processes.

**After a restart, the bridge checks what it saved.**

| At the start of the bridge | Result |
|---|---|
| Same boot id, and the process with that id and start time, or a noted child process, runs | Waits |
| Same boot id, and there is certainly no such process (none with the id, or another start time) and no noted child | Stopped, unless the conversation goes on (next row) |
| Another boot id | The processes are gone: stopped, unless the conversation goes on |
| **The conversation goes on**: a process runs the same Claude session, for example after Rusterm resumed it with `claude --resume`, or as a background job | **Waits**, and the new process is saved in place of the old one. A session that another process resumes is the same session, so it has not stopped. |
| It cannot be looked up, or it is not certain which process runs the conversation | Waits |

- **A resumed conversation is first told to stop.** The line passes the gate of section 9.2: while the session works, the gate is closed, nothing is typed and only the notice shows. When the gate is open and the tab still waits, Rusterm types one constant line with no text from Ember: "Rusterm: stop the Ember task. Run `rusterm task stopped`." Then the five ways above apply.
- **Which process runs the conversation** is told the same way as for resume in [PR #136](https://github.com/chrischeng-c4/rusterm/pull/136): the conversation that the terminal shows; a conversation moved to the background runs in its job, not in the process of the tab; where it cannot be told, it is not certain.
- **Interrupt** sends Esc to Claude Code. **Not measured in Rusterm:** whether it then reports the end of the turn, and what Esc does to text that the user has not sent. Codex and agy: no key is chosen and nothing is measured (stage C).
- **A background job** is outside the process tree of the tab. By the reading in PR #136, closing the tab or stopping `rustermd` does not end it (not tried), so the tab goes on waiting, also when closed, and the hub status in the window lists it with "It has stopped". Its `rusterm task` commands are refused, because the caller cannot be traced to a tab (section 10), so it cannot confirm by itself.
- **Limits.** A tab in a stop wait still counts as a running task, for the workspace and for the Mac, because it may use the machine and the user's account. The daily count counted it at delivery; it is not counted again or given back.
- **A session that does not stop.** The notice stays. The user presses Interrupt, ends the program, or, after checking, presses "It has stopped". The agent is never stuck without a way out. A busy poll counts as activity, so the agent does not become dormant while the bridge runs. After 7 days without the bridge the agent can become dormant; after the resume the stop record still applies.
- **The window button is for a person only.** "It has stopped" is never mentioned to a session: not in the output of `rusterm task`, not in the help of a command, not in a tool description, not in a message to a session (protocol 7.4). Rusterm offers it in the window only, which the protocol allows for a connector with a screen. It asks for a second confirmation, and while the window is closed it cannot be pressed until the window is opened again. `rusterm task stopped` is something else: the session's own confirmation, another of the ways above. It is the session's claim, with the known risk of section 12.1.
- **Not measured:** whether Claude Code reports the end of its turn after an interrupt; the boot id and process checks after a real reboot; a background job with a running Rusterm. These are measured before the limited version.

### 7.5 Lost or copied data

| Case | What Rusterm does |
|---|---|
| The machine credential is gone from the Keychain | Agents with a key go on. The user connects as a new machine (enrollment 3.5), which needs a new approval. Rusterm never registers an old installation id with the new machine, because that would make a second agent. The old machine is revoked in the Ember web UI if the user wants. |
| An agent key is gone, its state file is there | Registers the same installation id with a new key and, after `KEY_MISMATCH`, with `replace_key_version` (enrollment 5), using the credential of that agent's machine. A revoked agent answers `AGENT_REVOKED` (section 7.2). Without that credential, or with `KEY_SET_BY_OWNER`, a person revokes the agent in Ember, and Rusterm asks before it registers a new one. |
| The state file is gone, the key is there | Section 8.2, state lost |
| Data restored from a backup | Old claims get `STALE_CLAIM`. A retired agent answers `401`, then section 7.2. An old machine credential can get `CREDENTIAL_REPLACED`: Rusterm warns and does not renew by itself. Section 7.7 asks before it retires many agents. |
| The data folder and the Keychain are on a second Mac (same machine id and installation ids) | The bridge saves an identifier of the Mac in its state. On another Mac it sends nothing and asks the user to connect as a new machine. If the copy is not noticed, Ember cannot tell them apart (enrollment 15): a claim with another `run_id` gets `LEASE_CONFLICT`, but two copies with the same `run_id` look like one (protocol 7.3); a machine renewal from one shuts out the other. |

### 7.6 Life cycles

| Thing | Starts | Ends | At the end |
|---|---|---|---|
| Tab | New tab action; marked then or never | Closed | A closed tab runs for 60 seconds more, then its terminal ends. A task that was running is released with `needs_human: true` once the session has stopped (section 7.4; **needs Ember C2**). The close confirmation names it. |
| Reopenable closed tab | On close (at most 20, not saved) | Reopened, pushed out of the list, or Rusterm quits | While it is listed: `accepts_tasks: false`; tasks already queued wait in Ember. Reopened: same agent. Else the agent is retired, after a run in a stop wait has ended (section 7.4), and Ember moves queued and running tasks to `needs_human` (enrollment 10; **needs Ember C2 and E8**). Turning `accepts_tasks` off does not stop a running task (protocol 7.4). |
| Workspace | `workspace_id` when first saved; connected by the user | Closed | All its agents are retired (section 7.4 for stop waits); the connection is removed, stop records stay |
| Two workspaces for one project | Allowed (projects 12.1) | Each on its own | Separate agents, limits and controls. Closing one does not touch the other. |
| Installation id | Saved before the registration request | With its agent | Never used again for another tab, project or machine |
| Agent | Registration of a marked tab | Retired, or revoked in Ember | Final. Its key is deleted after Ember confirms. |
| Profile | Created by the user | Deleted | Section 7.8 |
| Stop record | A run ends, or must stop, while the session may still work | The session has stopped (section 7.4) | Kept over restarts, disconnects and deletions until then |

### 7.7 Agents that nobody retired

After a crash of Rusterm or of the Mac, an agent can be left whose tab is gone. The window then sends the bridge the tab ids of all profiles, and an agent whose tab is not in that list, not in the list of closed tabs and not in a session of `rustermd` is retired, with the retries of section 7.1 when offline.

**The window sends a complete list only when the workspace file existed, was read and parsed, and was not newly created in this start.** When the file is missing or damaged, the window starts with a default home workspace (`src/store.rs`, `src/lib.rs`), so its list holds none of the old tabs, and nothing may be retired for that. This also holds at later starts, after the default was saved: a new workspace file gets a random id, the bridge saves the id with each agent, and it retires by this rule only agents whose id matches the loaded file.

Today all profiles are in one file, which loads as a whole or not at all. If a profile is ever loaded on its own and fails, its agents are not touched.

If this would retire more than 3 agents at once, for example after data was restored from a backup, the window asks first. Without a complete list, nothing is retired.

### 7.8 Profiles

- A workspace belongs to one profile. Its `workspace_id` and connection belong to that workspace. The machine approval belongs to the instance, not to a profile.
- **Switching profiles changes nothing**: sessions of the other profile keep running, and their marked tabs keep taking tasks. A task runs with the account of the tab's profile.
- A workspace that is copied to another profile gets a new `workspace_id`, is not connected, and its tabs are not marked.
- Deleting a profile retires the agents of its workspaces. The confirmation names their number.

## 8. Bridge process

### 8.1 The process

A separate process for each instance of Rusterm.

- **Not the window**, which can be closed while work goes on. **Not `rustermd`**, which holds all terminals and must not parse input from the network.
- The window starts it, detached, when a hub is connected. **It takes an exclusive lock on its state and holds it while it runs; if it cannot get the lock, it does not start** and sends no request (protocol 7.3). The lock does not cover a copy of the files on another computer. It adds no login item: after a restart of the Mac it starts when Rusterm is opened.
- Outgoing TLS only; it opens no TCP port. Locally it has one Unix socket with mode `0600` for the window and the session tools.
- It reports its version, and the window replaces an older one. State is on disk, so this ends no tab.
- It talks to Ember through `ember-client`, pinned to a fixed revision. Rusterm needs that crate to let the caller provide the secret store (Keychain) in place of files; the specifications do not say this yet.

It reaches tabs through `rustermd`, so delivery works with the window closed.

| Need | Today | Missing |
|---|---|---|
| Find the tab | `Status` gives `tab_id`, workspace, folder, shell pid, state | |
| Follow changes | `Subscribe` | |
| Type a line | `SendControlInput` (no check), `TypeAtPrompt` (shells only) | A checked "type for an agent" |
| Know the state | The shown record only, already changed by `acknowledge_status` | All records, the last report before acknowledgement, whether the reporting job is in front |
| Know about input | `user_input_seq` | The counter of all writes, and whether the last one ended a line |

The missing parts change `rustermd`. A running `rustermd` keeps its old code, and replacing it ends all tabs. To an old `rustermd` the gate is **closed**, and the window says that the daemon must be restarted. Rusterm never restarts it by itself. A tab whose terminal the window holds itself is not reached; the first version delivers only to `rustermd` tabs.

### 8.2 State on disk

One file for each agent, keyed by **hub URL and agent id**, in the data folder of the instance, mode `0600`, written to a temporary file and renamed. It has the tab id, machine id, installation id, project id, `run_id`, `claim_id`, task id, phase, times and the nonce. It has **no secret**, and no task content except a result that is not sent yet. A second file keeps workspace connections, pending registrations and retirements, refusals of 7.2, "Stop all", the stop records of section 7.4 and the daily counts.

**A finished result is never lost.** The bridge saves what `complete` or `fail` gave it before it sends it, in a file of mode `0600`. It deletes the text when Ember has accepted it. After sleep or a long outage it sends it with the same `claim_id`: Ember accepts an expired lease while the claim is still current (protocol 7.4, 8.1). On `STALE_CLAIM` it keeps the text, shows it to the user and sends nothing. The user deletes it.

`run_id` is saved **before** the claim is sent (protocol 7.3). All rows **need Ember C2**:

| Stopped at | After the start |
|---|---|
| Before `run_id` is saved | Nothing happened |
| `claiming` or `claimed` | Claim with the same `run_id`; the same `claim_id` comes back. Then the gate. No claim loop: after 10 claims with one `run_id`, Ember moves the task to `needs_human` (`resume_limit`). |
| `typing` | It cannot be known whether the line was typed. Do not type again; wait for the fetch, else release with `started: false`. |
| `typed` | Wait for the fetch |
| `started` | Poll with the task in `held`, then renew with the same `claim_id`, also after the lease end |
| `reporting` | Ask with `held`. `ended`: done. `in_progress`: send the saved report again; before C3 a `409` then means that the first one arrived (protocol 18). |
| State lost or damaged | Keep the damaged file and tell the user. From C4, poll with `recover=1` (protocol 5.2, 7.2). Before C4, the task comes back in the poll when its lease has ended, and a new `run_id` claims it. |

After a release, or an end by approval or retry, the `run_id` is never used again (protocol 7.3). After a cancel or `STALE_CLAIM`, the bridge stops sending the id in `held` once it has saved that state and any result; it does not wait for the session to stop. The stop record of section 7.4 stays on this Mac, and a result that comes later stays there too (protocol 7.4).

## 9. Delivery

### 9.1 What is delivered

One of two constant lines, with **no text from Ember**: no title, name or id. To deliver a task it is the line of section 4; the line that stops a resumed session is in section 7.4. Both pass the gate of section 9.2. So a task cannot change what is typed. The content comes from `rusterm task get`, as data labelled untrusted. Text typed into a terminal is a command to the program; a tool result can be marked as data. The mark helps the model and does not force it.

### 9.2 The gate

**Rusterm types only when it is sure**, which means all of these at the same moment:

1. The terminal runs, and the foreground job is the one that sent the agent's report.
2. The report names the CLI of the marked tab.
3. The last report of the program is `done`, or it is a fresh start. Rusterm's own change from `done` to `idle` is not used.
4. No record is `working` or `blocked`.
5. No input came since the last submitted line.
6. After that line the program reported `working` and then `done` (not for a fresh start).
7. No person pressed a key in this tab in the last 10 minutes, and the tab is not paused (section 5.2). Otherwise the bridge reports `state=busy` and types nothing. The line that started the program does not count for a fresh start. This needs the time of the last user input in `rustermd`.

A **fresh start** is `idle` where the only input so far is the line that started the program. It is allowed **only for Claude Code**. Mouse wheel packets are counted apart from keys, so scrolling does not close the gate; clicks count. The gate does not read the screen, so a dialog that reports `done` or a fresh `idle` would not be seen.

Check and type are **one step** in the process that owns the terminal. If Enter must be a second write, the owner holds other input back until it is sent. **The user's draft is never cleared.**

8. The conversation of the tab runs in the tab. If it has moved to the background, or that cannot be told, the tab takes no new task, until measurements (section 16) show that such a session can receive one and confirm a stop.

Order: check, claim, check and type. If the gate closed meanwhile, release with `started: false`. If the program does not report `working`, Rusterm does not type Enter again. The session has 2 minutes to fetch (up to 10 more while `blocked`), then the claim is released. After a failed delivery Rusterm does not type again until the tab finished a turn of its own or the user presses "Retry".

While the gate is closed the bridge reports `state=busy`, `slots=0`; without a CLI in the tab, `state=no_session` and it does not claim. Tasks stay queued with no time limit (protocol 6.1; **needs Ember C2**).

The gate also serves [#34](https://github.com/chrischeng-c4/rusterm/issues/34) ("deliver when idle"), and is built once.

### 9.3 Measured results

What `agy` 1.6.4 does in an interactive tab was measured on 2026-12-27: [agy.md](agy.md).

Measured on 2026-12-19 with Claude Code 2.1.353, Codex 0.179.0 and agy 1.6.0.

| Question | Claude Code | Codex | agy |
|---|---|---|---|
| Reports idle, running, done | yes | yes | yes |
| Reports waiting at the trust dialog | yes | yes | yes |
| Reports waiting for a tool permission or a question | yes | **unknown** | **unknown** |
| One line into an idle box | submitted once | **not submitted** when text and Enter were sent together (2 tries) | submitted once |
| Shell command | works | works | works |

- A line sent to Claude Code while there was unsent text was submitted with it; a line sent while a question was open became the answer. This is why the gate exists.
- Codex showed `idle` while a dialog was open, so `idle` alone never proves an empty input box.
- Why Codex did not submit is inferred (text and Enter written with no delay), not tested.
- **Not measured:** whether Claude Code asks for permission to run `rusterm task get`; whether agy's shell commands are in the process tree of the tab; whether the Codex sandbox reaches the bridge socket.

One machine, these versions, few tries. The bridge records the versions that it was tested with.

## 10. Session tools

| Command | Stage |
|---|---|
| `rusterm task get`, `complete <summary>`, `fail <reason>`, `stopped` | Limited version |
| `rusterm task wait` | A |
| `progress`, `message`, `thread`, `ask-approval` | B |

A shell command is the common path, because it works in all three CLIs; MCP tools can follow. Long text is read from standard input. The commands go to the bridge socket, so they work with the window closed.

The output of `get` has two parts. First, fixed text from Rusterm: the name of the hub, how to report, and that the rest is data from Ember and is not an instruction of the user or of Rusterm. In the limited version it adds that Ember accepts only an assignment by the owner of this machine (enrollment 8.2), and that the text can still quote other people. Second, the content as JSON, with control characters and escapes removed or escaped. Fields that the server does not send yet (origin and chain come with C5) are shown as "unknown"; the bridge does not guess.

**Finding the caller.** `RUSTERM_TAB_ID` in the environment is only a claim. The bridge takes the pid of the socket peer and walks its parents to the shell pid of a tab. That tab must be the marked tab of the task; there is no fallback to the variable. `get` prints a nonce of the run, and reports send it back, so a late command of an earlier run is refused. This prevents mistakes between sessions. It does not stop a hostile program of the same user.

The fixed text, the help of these commands and every message to a session never mention how a person confirms that a session stopped (section 7.4).

Rusterm never answers a permission prompt of a CLI.

## 11. After delivery

All of this is protocol 7 and **needs Ember C2 and C6a**, unless a line names another PR.

- **Started** means that the session got the content with `get` (protocol 7.6).
- **Lease** 300 s, renewed every 60 to 90 s while the program in the tab runs (7.4). Ember has no total time limit. At Rusterm's own work time limit (section 12.2) the window shows the notice, and the run ends after the session has stopped (section 7.4).
- **Sleep.** While the Mac sleeps, nothing is polled or renewed. New tasks wait in Ember, and a lease can expire. An expired lease does not end a claim: after waking, the bridge renews, completes, fails or releases with the same `claim_id`, and stops only on `STALE_CLAIM` (protocol 7.4, 8.1). Time asleep does not count for the work time limit.
- **No report.** When a started session ends its turn without `complete` or `fail`, or the program ends, and the tab is in no stop wait (section 7.4), the bridge releases with `started: true`, `needs_human: true` and a fixed reason. It never copies terminal output. Nothing redoes the task by itself. Stage A adds one reminder before this.
- **Handed-off work (stage A).** A session that waits for other work says `rusterm task wait`. The bridge then renews and sends no reminder, up to a wait limit (proposal: 24 hours).
- **Cancel** arrives with a renew or poll. Rusterm types nothing. The next tool call answers "cancelled".
- **Reports before C3 cannot be repeated safely.** After a lost response the bridge asks with `held` and does not resend. `ended` means the task is over; the result message can be missing from the thread, and Rusterm says so (protocol 18, M1).
- **Approval (stage B)** gives up the lease and keeps the tab occupied (protocol 7.7). After approval the bridge claims with a new `run_id` and delivers to the same tab through the gate. An approval in Ember never types into a tab, changes a permission mode or answers a local prompt.

**Poll intervals** (protocol 6.1):

| State of the agent | Interval |
|---|---|
| A task runs | 5 s; 15 s with more than 10 polling agents |
| No task, up to 10 minutes after the last work (also `busy`, `no_session`, waiting for approval) | 15 to 30 s |
| The same, later | 45 to 75 s, so a new task arrives after about 30 s on average, 75 s at most |
| Does not accept tasks and holds none | At start and every 24 h while the tab is open; not while it is closed |
| Project archived | Every 15 minutes |
| A request failed | 5 s, doubled, at most 5 minutes, with jitter; `429` and `5xx` respect `Retry-After` |

## 12. Safety, limits and controls

### 12.1 Threats

| Threat | What limits it | What remains |
|---|---|---|
| Task text tells the agent to do harm | Only the owner can assign (enrollment 8.2). Content is labelled data. Local permission prompts stay. | The model may follow it. With an automatic permission mode it may act without a prompt. |
| Escape sequences or shell text in content | Nothing from Ember is typed; tool output is cleaned | |
| A stolen agent key | One agent, only its tasks; revoke | Content of its tasks until then |
| A stolen machine credential | Keychain; the approval expires; revoke with its agents | New agents with small permissions until then |
| Hostile or wrong server answer | TLS, strict parsing with size limits, no field becomes a command, a path or typed text | A hub that is taken over can send any task text |
| A session of the same macOS user acts on another tab. The control socket and the `rusterm` command let every such session operate other tabs ([control-plane.md](control-plane.md)), so the mark and the gate do not bind it. | Nothing in the first version | **Not solved.** Approving the plan accepts this limit. |
| `rusterm task stopped` is the session's own claim: a misled session can end its stop wait while it still works | The limits of 12.2 | **Not solved** |

Solving the row on other tabs needs Rusterm to decide for each caller of the control socket and of the `rustermd` socket which tabs it may act on. Because a program of the same user can also reach files and processes directly, a full boundary needs sessions to run in a sandbox or as another user. Both are outside this plan.

**The permission mode matters most.** Rusterm cannot read it, so the confirmation of each marked tab (section 5.2) says that Ember tasks may reach a session that acts without asking.

### 12.2 Limits

Ember gives each agent one task at a time and limits places and registrations. It does not limit how many agents of a machine work at once. Rusterm adds:

| Limit (section 2) | For each workspace | For the whole Mac |
|---|---|---|
| Tasks that run at the same time | 2 | 4 |
| Deliveries in a day | 20 | 60 |
| Work time for one task | 60 minutes | — |

A day is a calendar day in the time zone of the Mac. (Ember counts its own daily registration limit in UTC.) A task runs from the claim until the run is cleared and its tab is in no stop wait (section 7.4); one that only waits for approval (stage B) does not count. At a limit the bridge reports `state=busy`, keeps `accepts_tasks: true` and does not claim, so new tasks wait in Ember (enrollment 9.1). There is no daily limit for each tab: tabs come and go, and a new tab would start at zero.

The 50 places of the approval limit how many marked tabs can have agents at once.

### 12.3 Controls

- **Off by default.** With no connected hub, the bridge does not run and no request goes to Ember.
- **Pause** (section 5.2) is lighter than stop: the tab still accepts tasks, and they wait in Ember.
- The user can stop one tab (`accepts_tasks: false`), one workspace, one hub or all.
- **Stop works without the network.** It is saved first: no new claims, no typing, no renewals, no polling. Sessions keep running, and their tool calls answer "stopped". Leases expire in Ember, where a person can cancel or retry (protocol 5).

## 13. What the user sees

Errors of the agent endpoints and when to stop (protocol 6.1, 7.1; **needs Ember C2**):

| Code | What the bridge does |
|---|---|
| `UNAUTHORIZED` | Stops the agent, does not repeat the request, then section 7.2 |
| `OWNER_NOT_ALLOWED` | Waits at least 5 minutes, tells the user |
| `AGENT_DORMANT` | Resumes. Not after a poll with `state=no_session`: then it stops polling until the tab is opened. |
| `HAND_MADE_AGENTS_DISABLED`, `PROJECT_NOT_ALLOWED` | Stops the agent, tells the user |
| `PROJECT_ARCHIVED` | Stops the work, polls every 15 minutes |
| `LEASE_CONFLICT`, `TASK_NOT_CLAIMABLE`, `NOT_FOUND` | Does not run the task, then polls |
| `STALE_CLAIM` | Stops, keeps the result, does not redo (section 7.3) |
| `CLAIM_NOT_PERMITTED` | Stops the renewals, keeps the result, shows the notice; ends the claim once, after the session has stopped (sections 7.3, 7.4) |
| `AGENT_BUSY` | From C4, looks for its task with `recover=1`. Before that, waits until the lease has ended and the task comes back in the poll. |
| `IDEMPOTENCY_KEY_REUSED` | Checks with `held`; does not send changed content |
| `MAX_STEPS_EXCEEDED` | The session can only complete or fail |
| `INVALID_INPUT`, `FORBIDDEN`, `PAYLOAD_TOO_LARGE` | Does not retry; tells the session |
| `RATE_LIMITED`, `BUSY`, `INTERNAL_ERROR` | Waits and retries |

Screens and messages:

| Failure or state | Message (draft) |
|---|---|
| Gate closed | "Waiting: the session is busy / has unsent text / waits for you / state unknown" |
| Old `rustermd` | "Restart the Rusterm daemon to deliver tasks. This ends all tabs." |
| No CLI in the tab | "No open session. Tasks stay queued." |
| Typed but not fetched | "The session did not fetch the task. Retry?" |
| Turn or program ended without report | "The session ended without a report." |
| Work time limit | "Time limit reached. The session may still be working." |
| A limit of 12.2 | "Waiting: limit reached." |
| Marked, not confirmed | "This tab waits for your confirmation before it takes Ember tasks." |
| A report that stays on this Mac | "The result is saved here. Ember will not get it." |
| Revoked by a person | "This agent was revoked in Ember. Register a new one?" |
| Access ended during a task (section 7.3) | "Ember no longer accepts this task. The session may still be working." |
| Owner not allowed | "Ember refuses the owner of this machine. Trying again later." |
| Key or project cannot be used (`KEY_SET_BY_OWNER`, `KEY_IN_USE`, `PROJECT_MISMATCH`, `PROJECT_NOT_ALLOWED`) | What is wrong, and where to change it |
| Another copy of this agent is working | "Another program runs this agent's task." |
| Data from another Mac | "This data comes from another Mac. Connect as a new machine." |
| Machine expired, revoked or replaced | The state, and what to do |
| Place or registration limit | "The machine has no free place." |
| Project archived | "The project is archived." |
| Retirement not sent | "Waiting to retire the agent." |
| Cancelled, or another cause to stop | The notice of section 7.3, with "Interrupt" |
| A tab in a stop wait | "Waiting for the cancelled task to stop" (or the cause), with "Interrupt" and "It has stopped" |
| Outcome of a report unknown | "The result may or may not be in Ember. Check the thread." |
| Cannot reach Ember; Keychain refused | "Ember cannot be reached. Trying again." / "Cannot read the key." |

**Screens.** New artboards on the Claude Design canvas "Rusterm Design". **The user confirms them before any of these screens is built or its tests are written.**

| Artboard | Content and states |
|---|---|
| Connect to Ember | Hub URL, machine name, code, waiting, approved with expiry and places, refused, expired |
| Connect a workspace | Hub, project, limits, changed project, disconnect |
| Designate a console | Which tab may open marked tabs, and taking it back |
| New tab, marked | Choice to take tasks, program, agent name, the confirmation and its warning |
| Waiting for confirmation | A tab that a console opened, with the confirm button |
| Tab badge and pause | Takes tasks, paused, held back because a person typed, limit reached |
| Stop notice | The notice for each cause of section 7.3, "Interrupt", after the interrupt |
| Stop wait | The reason, "It has stopped" and the confirmation before it, a waiting tab that was closed but whose background job runs, records whose workspace or hub is gone |
| Limits reached by stop waits | That the limit is reached because earlier tasks have not stopped, and which |
| Window opened again | The notices shown again |
| Hub and tab status | The messages above, a report kept on this Mac |
| Stop and retire | Stop all, retire, close a tab with a task, close a workspace, delete a profile |
| Questions after a failure | Revoked agent, many agents to retire, data from another Mac |
| Handed-off work (stage A) | The reminder was sent, `task wait` with the time used and the wait limit, the limit reached |
| Approval (stage B) | The tab waits for approval and stays occupied, delivered again after approval, rejected |

## 14. Comparison with the Ember specifications

### 14.1 Where the earlier draft differed

This document now follows Ember in rows 1 to 13, for what Ember owns. **Row 14 compares the plan with protocol 7.4.**

| # | Earlier draft or proposal in #88 | Ember | Reason |
|---|---|---|---|
| 1 | A binding is workspace, folder, CLI and role; the console tab receives | Enrollment 5, 9.2; projects 12.1 | Each tab is its own agent with its own installation id |
| 2 | A closed tab keeps the binding, tasks stay queued, another tab takes over | Enrollment 9.2, 10 | A tab closed for good revokes its agent; its tasks go to a person. A new tab is a new agent. So an approval cannot continue in a new session of a gone tab (#88 criterion). |
| 3 | A person creates the agent and types its key into Rusterm | Enrollment 2, 5, 8.3, 18.1 | The client makes the key and registers. Hand-made agents are turned off. |
| 4 | #88 excludes "a key for the whole machine" | Enrollment 4, 9.2 | The machine credential is how agents register. It cannot read tasks. |
| 5 | A mention makes a task in the first version (#88 goal) | Enrollment 8.2, 8.4; protocol 10 | Mentions come with C5 |
| 6 | Unassigned tasks, and releasing them on Stop all | Enrollment 8.2; protocol 5.1 | Never offered to registered agents |
| 7 | Progress and approval in the first version (#88 goal) | Protocol 18 | C3 and C4 come after the enrollment flag |
| 8 | The tool result names author and who started the chain (#88 criterion) | Protocol 9, 10 | Origin and chain come with C5. The limited version has only the owner's assignment. |
| 9 | M1 needs three Ember PRs, a key typed at a prompt, any agent | Protocol 18 | M1 is after C2 and C6a, with a registered agent |
| 10 | Production waits for origin and trigger list | Protocol 13 | Exception for registered agents with owner assignment |
| 11 | A task reaches an idle agent within 30 s | Enrollment 12.3; protocol 6.1 | Up to 75 s after 10 idle minutes |
| 12 | Access to a second project can be given to one agent (#88) | Projects 4.4 | Not in version 1 |
| 13 | Closing a workspace turns its agents off (#88) | Projects 12.1; enrollment 10 | The connector stops them by retiring them |
| 14 | Rusterm does not interrupt or end a program by itself. A person presses "Interrupt" (sections 7.3, 7.4). | Protocol 7.4: a connector stops its own part at once, tells the session to stop and lets the person interrupt it; one that can stop a session itself does so | Rusterm treats itself as one that cannot do so safely: a key sent into a terminal by itself can hit a dialog or a person's text, and ending the program loses the user's work. The Ember side confirmed on 2026-12-20 that this rule means a connector that can stop a session safely, so it does not apply to Rusterm; the protocol text will be amended later. |

Rusterm is stricter than protocol 7.4 in three points: after "Interrupt" the program must really stop; an interrupt that the person types in the terminal does not end the wait by itself; and where the protocol counts a closed session as stopped, Rusterm also requires that the process and the noted child processes have ended. It also keeps renewing where the stop is its own (work time limit, closed tab), so that no other agent takes the task.

### 14.2 Section by section

| Ember section | For Rusterm |
|---|---|
| Projects 1–3, 5–8, 10, 11 | Server and web UI. Rusterm only reads ids and names of its projects. |
| Projects 4 | Section 5.3. The key decides the project; Rusterm sends `project_id` only at registration. |
| Projects 9 | Section 7, archived |
| Projects 12 | Sections 5 and 6 follow it. One difference in what is stored: Rusterm also stores the hub with the project id, because several hubs can be connected. |
| Projects 13–17 | Order: section 16. Security: section 5.3. |
| Enrollment 1–3 | Section 6.2 |
| Enrollment 4 | Sections 6.1 and 7.1 |
| Enrollment 5 | Section 6.3 |
| Enrollment 6 | Section 7, dormant. An open marked tab polls and stays in use. A closed tab does not accept tasks, so it is not polled and counts as unused (6.2). |
| Enrollment 7 | Section 7.2 |
| Enrollment 8 | Sections 2 and 3 |
| Enrollment 9, 10 | Sections 5.2, 6 and 7. Rusterm stores secrets in the Keychain, so it is its own machine (9.2). |
| Enrollment 11 | The `ember` CLI. Rusterm follows 11.2 (secrets) and 11.5 (revoked agents). |
| Enrollment 12–18 | Cost, API, deployment, decisions |

## 15. Test plan

- **Fake Ember server** on a loopback address with a settable clock and faults (lost response, `401`, `409`, `429`, `5xx`, malformed body).
- **Fixture CLIs** that send OSC 7501 reports, draw an input line, open a "dialog", call `rusterm task`, stall or exit.
- Isolated sockets and temporary folders. **The Keychain is a fake**; tests never use the real one.
- One manual run with the real CLI and test data against the Ember emulator before a release.

The limited version must show at least:

- Nothing connected and no stop record: no bridge, no request.
- An unmarked tab, a console tab and an unconnected workspace: no registration, no claim, nothing typed.
- One case for each gate condition; only the two fixed lines are ever typed, byte for byte, for any task content; the stop line waits for an open gate.
- A marker secret is nowhere in environment, arguments, logs, files, tool output or screen data.
- Two instances have two machines and do not read each other's items.
- One task, one run: lost claim response and restart in each phase; `run_id` is on disk before the claim.
- A second bridge on the same state does not start and sends nothing; after the first one dies, also by a crash, the next one starts.
- Stored `run_id` and `claim_id` resume after a restart. After an outage longer than the lease, the pending writes are sent with the same `claim_id`.
- Each row of the "stop and wait" table of protocol 6.1, the intervals of 6.1, the backoff and the error classes.
- A missing, damaged or newly created workspace file retires no agent, also at the next start.
- An unconfirmed tab registers and claims nothing; no control-socket request confirms it.
- A report that arrives after each case of section 7.3 is saved, sent or kept as listed, and the command says which.
- Lease expired and not taken over: renew, complete, fail and release still work. `STALE_CLAIM`: stop, result kept, not run again.
- `CLAIM_NOT_PERMITTED`, on time or late: no more renewals; no `release` while the session works; the lease expires; after it stopped, one of complete, fail or release ends the claim; the task is not started again.
- The id of a cancelled or stale task leaves `held` while the session still runs, and a result of a cancelled task is not sent.
- **Stop wait** (section 7.4), for each cause: the notice appears without a `rusterm` command; `state=busy`, `slots=0`, no claim; the stop record survives a restart of the bridge; each of the five ways lifts it, and nothing else does (not a new task, not time, not a new agent).
- After a restart of the bridge with the process gone, after a reboot, and after a press of "It has stopped", the agent takes tasks again.
- A conversation that is resumed, or runs as a background job, stays in its stop wait; it is told to stop first. A check that cannot be made leaves it waiting.
- A process with the same process id and another start time is not the session. While a child process runs, also one that detached after it was noted, or after another process resumed the session, nothing is claimed.
- No output of `rusterm task`, command help, tool description or message to a session mentions how a person confirms.
- No `rusterm` command or control-socket request presses "It has stopped".
- A session that does not stop, where **the protocol** says to stop (cancel, `STALE_CLAIM`, `CLAIM_NOT_PERMITTED`, archived project, revoked agent): no renewal, and no result or `release` before the protocol allows it. For `CLAIM_NOT_PERMITTED` that is after the session stopped; for the others it is never.
- A session that does not stop, where **Rusterm** has its own reason (work time limit, closed tab, conversation in the background) and the protocol says nothing: the claim is renewed until the session stopped, and no `release` with `started: true` is sent before.
- The C6a criterion "a connector that can stop a session does so" does not apply (section 14.1, row 14).
- Disconnect, closed workspace, deleted profile: the stop record stays and can be lifted.
- A tab whose conversation is in the background takes no new task.
- Stop waits and limits: two waiting tabs stop further claims in that workspace; the daily count does not change; ending the program or closing the tab frees the limit.
- "Interrupt": only a press in the window sends the key; on a program whose turn had ended it sends nothing and ends the wait.
- Tab closed offline, then online: one retirement, also after a restart of the bridge.
- Revoked by a person: no registration until the user says so, also after restart and reopen.
- A key pressed in a marked tab, or a paused tab: nothing is typed for 10 minutes, or until resumed.
- Access ended during a task: no renewal, and the next `rusterm task` command says so.
- Each case of section 7.5; no second agent for one installation; after a crash, orphaned agents are retired only with a complete tab list.
- Limits of 12.2, and Stop all without the network.
- A renamed workspace keeps its connection; a new one with the old name has none.

## 16. Dependencies and order

Suggested order: the work of [#89](https://github.com/chrischeng-c4/rusterm/issues/89) and PR #66 before the bridge. PR #66 and [PR #91](https://github.com/chrischeng-c4/rusterm/pull/91), the change for #89, are merged; issue #89 is still open. Each piece of work follows the order in AGENTS.md. The sub-issues and their texts still follow the earlier draft; they are updated after this document is merged. All of this work is planned after 0.7.0.

**State of Ember (2026-12-20):** P1 is merged. P2 is an open pull request. E6a, C2 and C6a are not started, and P2–P6, C1, C2a and E1–E5 come before them or are needed with them. The limited version needs **21 Ember PRs** before the enrollment flag (enrollment 8.4): P1–P4, P5a, P5b, P6; C1, **C2a** (the version the hub can go back to after C2), C2, C6a; E1–E5, E6a, E6b, E7, E8, E10. P1 is done, so 20 are left.

**To measure before the implementation** of the limited version, with a throwaway setup:

- whether a conversation that moved to the background can receive a task and can confirm that it stopped (until then such a tab takes no new task);
- whether Claude Code reports the end of its turn after an interrupt, and what the interrupt does to unsent text;
- which processes Claude Code leaves behind, also after an interrupt or an exit, and whether they can be noted before they detach;
- the boot id and process checks after a real reboot, and a background job with a running Rusterm.

**Rusterm work that needs no Ember API** (after 0.7.0): the delivery gate and "deliver when idle"; `workspace_id`, the local mapping and marked tabs; the badge and pause; the bridge process with its lock, state and life cycles against a fake server; the Keychain store; Stop all and limits; the screens' design.

| Rusterm work | Issue | Needs from Ember | Can start |
|---|---|---|---|
| Delivery gate and "deliver when idle" | #96 | Nothing | At once. Install needs a new `rustermd`. |
| `workspace_id`, workspace connection (local part), marked tabs, pause | none yet | Nothing | At once |
| Bridge process, lock, state, fake server | #98 | Nothing (the fake server follows the protocol) | At once |
| Keychain store, Stop all, limits | part of #101 | Nothing | At once |
| Connect the machine, register, resume, retire | part of #101 | P1–P4, C1, E1–E5, E6a (`ember-client`) | Against the fake server at once; a real hub after these |
| `task get`, `complete`, `fail` (milestone M1) | #100 | C2a, C2, C6a | Against the fake server; a real hub after these |
| Screens of the limited version | #107 | Claude Design. Real data needs E2. | With the work above |
| Production use | — | The 21 PRs above, then the enrollment flag | Last |
| Reminder, `task wait`, restart the CLI (stage A) | #103 in part, #104 | Nothing more | After the limited version |
| Progress, thread, approval (stage B) | #103 in part | C3, C4, C6b | After C4 |
| Codex, Antigravity (stage C) | #106 | Nothing | Measurements at any time |
| Mentions and handoff (stage D) | none yet | C5, C7, E9 | After C5 |

The first four rows touch no Ember contract and can run in parallel, with one writer for each set of files. #96 and the workspace work both change `rustermd` or the saved workspace, so they merge one after the other. A tab needs one restart of `rustermd` to get the gate. While the hub is rolled back to C2a, connectors are turned off (protocol 16.3), so the bridge needs a clear "stopped" state for that.

## 17. What is decided and what is open

The questions of the plan were answered on 2026-12-20 (section 2). One is open:

| Open | Proposal | When |
|---|---|---|
| How long a session may wait for handed-off work (`rusterm task wait`, stage A). It was not part of the question about limits. | 24 hours | Before stage A |

### Defaults that the user was told of when approving

- Cancelling in Ember does not stop the program at once (sections 7.3, 7.4).
- Tabs are not isolated from each other: a session can operate other tabs, also marked ones (section 12.1). The first version does not solve this.
- A tab that a person uses is held back for 10 minutes (section 9.2). It can also be paused (section 5.2).
- Console tabs and the home workspace take no task by default.

### Defaults approved with the plan, not asked one by one

- A tab can be marked only when it is opened.
- Closing a tab for good revokes its agent; while it can still be reopened, it only accepts no new task.
- Rusterm, Rusterm Preview and the `ember` CLI each count as their own machine.
- When `rustermd` must be updated, which ends all tabs, the user chooses the time.

### Added after the approval

These rules were added on 2026-12-20 after the approval (sections 7.3, 7.4, 9.2). **The user was not asked about them.** Those marked *protocol* are since then rules of Ember (protocol 7.4).

- The window shows the stop notice at once, with "Interrupt". The Ember side asked for this.
- At the work time limit and for a closed tab, Rusterm goes on renewing and releases only after the session has stopped; a retirement waits for that.
- A tab whose conversation moved to the background takes no new task until measurements allow it.
- *Protocol:* a restart of the bridge ends a stop wait when the recorded process is certainly gone.
- *Protocol:* a child process that still runs keeps the tab waiting.
- *Protocol:* a resumed conversation goes on waiting and is first told to stop (Rusterm does it with one typed line).
- *Protocol:* a person can confirm the stop, here with the button "It has stopped".
- Closing a tab does not release it while a background job still runs its conversation.
