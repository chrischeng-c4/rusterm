# Restart the window, and say when a new build is installed

Issue: #125. Epic: #35 (background rustermd). This document is the design. It is approved before any test or code is written (AGENTS.md, step 1 and 2).

## What exists today

- `⌘Q` with live tabs opens the quit dialog (`src/lib.rs` `close_requested`, `src/dialog.rs` `quit_dialog`). Its choices: Cancel, *全部停止並離開* (`quit_stop_all`, which calls `daemon.shutdown`), and *僅關閉視窗（保留 Sessions）* (`quit_detach`, which only closes the window).
- `daemon_upgrade::relaunch` (`src/daemon_upgrade.rs`) reopens the bundle with `/usr/bin/open -n <bundle>`. The old window does not wait for anything: it closes at once.
- The workspace file is written by `store::Saver` (`src/store.rs`). Each write is a temporary file that is flushed and renamed over the saved file, then the folder is synced. The saver thread is joined when the saver is dropped, so a dropped saver has written its last state.
- The window of a new build that meets an old rustermd is `daemon_upgrade::app` (protocol mismatch). It stops the old rustermd only after confirmation.

## 1. How the new window waits for the old one

`open -n` starts a second process while the old window is still open. Two windows must not attach the same tabs or write the same file, so the handoff uses a marker file in the channel folder (`~/Library/Application Support/rusterm/` or `.../rusterm-preview/`, next to `workspaces.json`):

`restart.json`

    {
      "token": "<random, 128 bit>",
      "old": { "pid": 1234, "started": "<process start time from the kernel>" },
      "build": "<version+sha of the old window>",
      "state": "requested | started | attached | failed",
      "reason": "<only when failed>",
      "tabs": 3
    }

Sequence:

1. **Old window** (on `restart` or the menu item, after confirmation if needed): it does not stop anything in rustermd. It writes its current state through its `Saver` and keeps the `Saver` running; it does **not** drop it before `started`. It writes `restart.json` with `state: requested` and starts `open -n <bundle> --args --restart <token>`. It waits up to 12 s for `state: started` (the control connection gives up after 15 s, so the wait stays below it). Changes made during this wait are queued in the same `Saver`, so they are written too.
2. **New window** starts with `--restart <token>`. It writes `state: started` and its own pid. It shows *Waiting for the previous window to close*. It does not read the workspace file and does not create a saver yet.
3. **Old window** sees `started`. It answers the control call (see 5), drops its `Saver` (the drop joins the writer thread, so the last state is on disk), closes its control server (so the socket path is free) and closes the window. It exits.
4. **New window** polls the old pid. It is gone when the pid does not exist or the start time differs (pid reuse). Only then does it read the workspace file, create the saver, attach to rustermd by the same ids, and write `state: attached` with the tab count. On any error it writes `state: failed` with the reason and keeps its window open with the error.

If step 2 does not happen within 12 s, the old window stays open and says why (*Rusterm could not start the new window: …*). Nothing is stopped. If `open` itself fails, the same happens.

**Failed start after a dropped Saver.** If the old window has already dropped its `Saver` (for example after `started`, and the new window then fails before it attaches) the tabs stay in rustermd and the old window is gone. If the handoff is abandoned in any other way after a `Saver` was dropped, the old window recreates it with `store::Saver::new(file, known)`, where `known` is the state last written, and saves the current state again. Changes made after the recreation are written as usual. Test: a failed start leaves every change made during the wait in the file, and a later change is still written.

A marker whose `state` is `attached`, `failed` or `not_started` stays until the next restart overwrites it, so that `rusterm restart` can read the answer; it blocks nothing. A marker older than 5 minutes is ignored.

Pid and start time together identify the old process; the token identifies this restart. Two restarts at once: the second `requested` is refused while a marker is in state `requested` or `started`.

## 2. Tabs that do not run in rustermd, and private terminals

- **In-process tabs.** When no rustermd is reachable, the window runs its sessions itself (`client: None` in `live_app_auto_daemon`). Closing the window ends them. These are counted as *would end*.
- **Private TTY tabs** (`rusterm tty`, `docs/private-tty.md`). They are temporary foreground tabs outside the saved layout. They are counted as *would end* too. Step 4 checks whether they run in rustermd; the count follows the check.
- **Tabs in rustermd.** They keep running. Nothing about them changes.

When the count of *would end* is greater than zero, the restart asks first: the dialog names the tabs (*2 tabs run outside rustermd and end when Rusterm restarts.*) and offers **Cancel** and **End 2 and restart**. Cancel changes nothing: no marker, no spawn, no close. When the count is zero, the restart does not ask.

The ⌘Q dialog gets a third choice *重新啟動 Rusterm* between the two existing ones. It appears under the same condition as the dialog (live sessions exist). The menu item *Restart Rusterm* is always there.

## 3. How the installed build is read, without starting it

Two facts are needed: the build (version and git sha) and the rustermd protocol it speaks.

- **Build.** `scripts/bundle-app.sh` writes `CFBundleShortVersionString` and `CFBundleVersion` (`<version>+<sha>`) into `Contents/Info.plist`. It is read with a plain file read, no process. This is the first check.
- **Protocol.** The plist does not carry it. The protocol is a constant in `src/daemon.rs` (`DAEMON_PROTOCOL_VERSION`). The installed binary reports it with a new `rusterm --version --json` command. It is handled in `main.rs` before the GUI starts, like `rusterm daemon`, so it starts no window. It is probed like rush's version (`src/build_info.rs` `probe`): `env_clear`, `PATH=/usr/bin:/bin`, stdin and stderr null, 500 ms limit, a 1 KiB read, and strict validation of the output. Output: `{"version": "...", "git_sha": "...", "rustermd_protocol": 2}`. It is the same flag rush uses (`rush --version --json`); no separate `rusterm version` command is added.
- **Running rustermd.** Its protocol comes from `status.protocol_version`. A protocol 1 daemon does not send that field (`src/daemon.rs`), so a missing field means 1.

The notice compares the installed build with the window's own build and the installed protocol with the running rustermd's protocol.

Cost and threads: the version probe and `codesign --verify` run only when the Info.plist build differs from the running window's build. They run on a worker thread, never on the UI thread, and the result comes back to the window through a channel.

## 4. How a half-finished install is recognised

`bundle-app.sh` writes in this order: `Info.plist` (new), then the binary (`MacOS/.rusterm.tmp.<pid>`, renamed into place), then the icon, then the signature, then LaunchServices, then rush and the link. So during an install the plist and the binary can disagree, or the signature can be out of date.

The notice is shown only when **all** of these hold, checked on two polls in a row:

1. No `MacOS/.rusterm.tmp.*` file exists in the bundle.
2. `codesign --verify --deep --strict` on the bundle passes.
3. The plist `CFBundleVersion` equals the build reported by the binary (`rusterm --version --json`).
4. The binary's modification time is at least 10 s old.

Polls run every 20 s, so the notice appears within about a minute of a finished install, also when the version number is the same (the sha differs). A build that fails check 2 or 3 is never shown as installed.

Open point: a completion marker written last by `bundle-app.sh` would make check 1 and 4 exact. It means a change to `scripts/bundle-app.sh`, which another session is changing (see *Files*).

Dismissal: the dismissed build (`version+sha`) is stored in `dismissed-build.json` in the channel folder. A new build shows the notice again. The workspace file is not changed.

Protocol change: if the installed protocol differs from the running rustermd's, the notice says *All tabs must stop before the update.* Its button goes through the existing `daemon_upgrade` confirmation (*Stop all and update…*). Nothing stops without it. If the protocol is the same, the restart keeps rustermd running.

## 5. `rusterm restart` from a tab, and the answer when the window ends

- The CLI sends a new control method `app.restart` with `{"confirm": false}` to the channel's control socket (stable or Preview, as `client_socket_path` picks it).
- If nothing would end, the window starts the sequence of section 1 at once. If something would end, the window shows the dialog of section 2 and the request waits for the answer. The CLI prints *waiting for confirmation in the Rusterm window*. Cancel answers with an error.
- Protocol change: the window first asks in the old window (the existing *Stop all and update…* confirmation). Only after the confirmation does it stop rustermd, then restart. If the user cancels, or the stop fails, the old window and its tabs stay as they are: no marker, no spawn, no stop.
- After the new window attaches, it compares the set of tab ids in rustermd with the set of ids saved before the restart (not only the count). A different set is `state: failed` with the reason, and the window shows the error.
- The old window answers the control call when it has `state: started`. The answer is *restarting*, not *restarted*: the old window is about to end.
- The CLI then polls `restart.json` every 250 ms, up to 60 s. It prints the result of the new window: `attached` (with the tab count) or `failed` (with the reason).

Exit codes: `0` attached. `1` cancelled in the window. `2` the new window did not start (the old window is still open). `3` the new window started and failed to attach, or the 60 s passed, or the window did not answer the request, so nobody knows whether it restarts. Nothing is stopped in any case, except what the user confirmed.

A tab that calls `rusterm restart` runs in rustermd, so its own shell lives on. The restart does not stop it.

`rusterm restart` takes no arguments. `--help` and `-h` print its usage, and any other argument is refused with exit code 1; neither restarts the window.

Preview: `rusterm-preview restart` uses the Preview control socket, its folder, and `open -n` on `Rusterm Preview.app` (the bundle of the running executable). The stable app is never addressed.

## Limits of the design

- **Read-only reviewer tabs (`#515`).** `SavedTab::read_only` and `SavedTab::read_only_sessions` persist the read-only mark and its bound conversation IDs (Claude IDs or `agy:<id>` keys) in `workspaces.json` (omitted when `false`/empty; older files load without them; an older version drops them on save). A hand-started conversation in the same tab does not receive the mark, and inner Claude Code sessions are ignored (`#573`). Reattaching to `rustermd` and reopening closed tabs keep the mark. Both automatic restart (`src/resume_once.rs`, `Rusterm::resume_command`) and manual resume (`src/start_claude.rs`) write `--settings` to `<channel_data_dir>/read-only/<hash>.json` (mode `0600`) and pass `--permission-mode dontAsk --tools Read,Glob,Grep,Bash --settings '<file>'`; if it cannot be written or the folder is missing, the tab stays waiting and never resumes writable. Read-only `agy` tabs stay waiting rather than resuming writable. The combined sandbox + `gh` + MCP configuration after a resume is **not proven** with real agents yet.
- Two windows exist for a short time (old until `started`, new until the old pid is gone). Only the old window writes the file during that time, and only before `started`. The new window reads the file after the old one is gone.
- If the new window fails after `started` (for example rustermd cannot be reached), the old window is already gone, and the tabs stay in rustermd. The window says why, and the user can start Rusterm again. This is the only case where the user needs to act after a failed restart.
- The control socket (`/tmp/rusterm-ctl-<uid>.sock`) is held by the old window until `started`. The new window binds it only after the old pid is gone.

## Tests (implemented in `src/restart.rs`, `src/restart_window.rs`, and `src/restart_ui_tests.rs`)

Stub `open` (a script on a temporary `PATH`), temporary sockets and folders, a fake rustermd. No real Rusterm, rustermd or rush is started. Tests will cover each acceptance criterion of #125, the marker states, the pid-reuse check, cancel changing nothing, the install checks 1 to 4, and the exit codes.

## Files

Step 4 changes: `src/daemon_upgrade.rs`, `src/dialog.rs`, `src/lib.rs`, `src/store.rs`, `src/control.rs`, `src/main.rs`, `src/build_info.rs`, `src/daemon.rs` (read only), and possibly `scripts/bundle-app.sh`.

Another session currently changes `src/daemon_client.rs`, `src/control.rs`, `scripts/bundle-app.sh` and parts of `src/live.rs`. Before step 4, the files that are free are asked for at the console session.

## Design (Claude Design)

Canvas "Rusterm Design", page "Current: App lifecycle" (new artboards only; existing screens are unchanged). Until 2026-12-21 they were on the page "Profiles", row at y 11632. `Restart-menu` is on the page "Archive", because the menu was never built:

- Menu entry: `#artboard-Restart-menu`
- ⌘Q dialog with the third choice: `#artboard-Restart-quit-dialog`
- Notice, normal: `#artboard-Restart-notice`
- Notice, all tabs must stop: `#artboard-Restart-notice-stop-all`
- Question when something would end: `#artboard-Restart-would-end`

Open questions for the approval:

1. Language. The notice and the menu are in English, like the daemon update screens. The ⌘Q dialog and the question are in Chinese, like the existing ⌘Q dialog.
2. Shortcut for *Restart Rusterm*. None is proposed.
3. The ⌘Q dialog gets *重新啟動 Rusterm* as a separate row, because four buttons do not fit in 540 px.
4. Tabs counted as *would end*: in-process tabs and private TTY tabs. Step 4 verifies whether `rusterm tty` tabs run in rustermd.
5. Completion marker: a `bundle-app.sh` change that writes a marker last would make the install check exact. The script is held by another session.
6. New command `rusterm --version --json`, and the dismissed build kept in `dismissed-build.json`.

## Decisions (approved by the user on 2026-12-19)

- a. Language: notice and menu in English; ⌘Q dialog and the "would end" question in Chinese.
- b. No keyboard shortcut for *Restart Rusterm*.
- Menu entry: the pinned Weave revision (`743e7d4`) has no native menu API (Surface has `with_native_menus`, Weave does not pass it on). The menu entry is therefore replaced by a *Restart Rusterm* button in the App settings window. The user agreed to this fallback on 2026-12-19. The menu artboard is not used.
- c. The ⌘Q dialog has *重新啟動 Rusterm* as a separate row.
- d. "Would end" covers in-process tabs and private tty tabs; step 4 verifies whether `rusterm tty` runs in rustermd.
- e. `scripts/bundle-app.sh` is not changed; the install check uses the four checks of section 4.
- f. `dismissed-build.json` in the channel folder stores the "Later" build.
- g. The issue is a sub-issue of epic #35 (linked on 2026-12-19).

## Notice layout

The notices are one line in the content column, between the tab strip and the terminal. They do not cover the traffic lights, the sidebar, the tab strip or the terminal. Both notices use *Later* as the secondary button. Artboards: `#artboard-Restart-notice`, `#artboard-Restart-notice-stop-all`.

## Version query and the rush probe (review of #125, 2026-12-19)

- `rusterm --version --json` now prints `rustermd_protocol`. It is the protocol constant of that build.
- The probe of an installed bundle sets `RUSTERM_VERSION_SKIP_RUSH=1`. Then the query does not start rush at all, so a stuck rush cannot use up the 500 ms limit. The output is the same JSON, without rush's result. Without the variable, the output is unchanged apart from the new field.
- A build with the old name (Hangar) prints `hangard_protocol`, which is read too. An older build prints neither field and does not know the variable. Its version and sha are still read, so the install checks still run. Its protocol is **unknown**, and an unknown protocol is never taken as the same as the running one.
- Unknown protocol shows the "all tabs must stop" notice (`#artboard-Restart-notice-stop-all`), with the text *Rusterm X needs a newer rustermd. All N tabs must stop before it can update.* Nothing stops until the user confirms in the existing *Stop all and update…* dialog. This is the same flow as a known protocol change.
- Tests: `version_query_tests` in `build_info.rs` (JSON field, skipped rush not started, stuck rush not waited for when skipped); `restart_probe_tests` (variable passed by the probe, probe returns within 2 s with a stuck rush, old build gives version and sha with protocol unknown).

## Flows as implemented (`src/restart.rs`, wired via `src/restart_window.rs`)

The old window calls `request_restart` with injected dependencies: `confirm` (the question, only when `needs_confirm`), `stop` (rustermd, only when `stops_rustermd`), and `open(token)` (in production `open -n <bundle> --args --restart <token>`; in tests a stub). Order: already waiting? → confirm → stop → write `requested` → open → wait for `started`.

| Failure | Result | Old window | Tabs |
|---|---|---|---|
| Another restart waits | `AlreadyWaiting` | stays, says so | unchanged, question not asked |
| User cancels | `Cancelled` | stays | unchanged, no marker |
| rustermd stop fails | `StopFailed` | stays, shows the error | unchanged, no marker, no open |
| open fails | `OpenFailed` | stays, shows why | unchanged; marker `not_started` |
| new window never says `started` (12 s) | `NotStarted` | stays, shows *the new window did not start* | unchanged; marker `not_started` |

The new window calls `new_window_starts` (only a `requested` marker with its own token), then `wait_for_old_window` (the old pid is gone, or its start time differs; after the timeout the marker is `failed`), then `attach_and_check` with the saved tab ids. A different id set, or an attach error, is `failed`; the window shows the reason. Success is `attached` with the tab count, and the CLI exits 0.

A new window that is closed before it had its tabs, on [the page of the wait](window-and-rustermd.md#a-picture-before-the-answers-352) or on one that says why there are none, is `failed` too, with the reason *the window was closed before the tabs were there*. Without this the marker would stay `started` and refuse the next restart for 5 minutes. Only a window that is killed leaves it so.

The old window's `Saver` stays alive until `started` (see section 1). A `failed` or `not_started` marker never blocks the next restart.

Wired via `src/restart_window.rs`, `src/lib.rs`, `src/dialog.rs`, and `src/control.rs` (see [As wired](#as-wired-2026-12-20) below).

## Wiring order (after the security fixes merge; no build until then)

1. **Off the UI thread.** `request_restart` blocks for up to 12 s, so the window starts it on a worker thread. The worker reports back through a channel, and the UI thread applies the result. The UI thread never waits for `started`.
2. **Old window order.** `request_restart` returns `Ok` → the window writes its last state through the `Saver` and drops it (joins the writer thread) → it answers `rusterm restart` over the control socket with *restarting* → it closes its control server → only then it closes the window. A refusal or failure answers the control call with the error and the window stays open.
3. **New window.** At startup, if `restart.json` holds a `requested` marker with the token from `--restart <token>`: call `new_window_starts`, then `wait_for_old_window` for at most 10 s, before the window opens. If the old window is still there after 10 s, a window opens that says so; it reads no file, starts nothing and offers only *Close window*. Otherwise: read `workspaces.json`, create the `Saver`, attach to rustermd, create the control socket, then `attach_and_check`. Before the old pid is gone, the new window does not read the workspace file and does not create the control socket.
4. **CLI.** `rusterm restart` sends `app.restart`, gets *restarting*, then polls `restart.json` (250 ms, up to 60 s) and exits with `outcome(marker)`.
5. **Checks.** Clippy and the full workspace tests run once after the last change.

## As wired (2026-12-20)

- **Would end.** Private terminals (`rusterm tty`, the sign-in terminal) always run in the window, never in rustermd. Without rustermd every tab does. When the count is above zero, the restart asks first (artboard `Restart-would-end`); `rusterm restart` then exits 1 and the window shows the question.
- **Stop all and update.** A build with another protocol, or an unknown one, shows the red notice (artboard `Restart-notice-stop-all`). Its button shows the same confirmation as the upgrade screen. The window sets its quit flag before rustermd stops, so the Claude ids stay in the saved file.
- **Claude conversations without a saved id.** Before anything stops tabs, the window looks for the Claude sessions again and saves what it finds (`claude_scan`). Approved by the user on 2026-12-20: artboards `Restart-stop-all-checking`, `Restart-stop-all-check-failed`, `Restart-quit-stop-checking`, `Restart-quit-stop-check-failed` and their copy.
  - The check takes at most 5 s. The window stays usable, the stop button cannot be pressed, *Cancel* works, and a second press starts no second check.
  - ⌘Q *全部停止並離開*: with nothing wrong, the stop goes on by itself. A restart that would end tabs uses the same lines in its own dialog.
  - Some conversations cannot be resumed: the dialog names at most three and waits, with the button 「仍要全部停止」 (⌘Q, would end). *M* is the number of names left out.
    - All listed tabs have no saved id: *N Claude conversations have no saved id and cannot be resumed automatically: a, b, c and M more.* (approved) / 「N 個 Claude 對話沒有存到 id，無法自動接回：A、B、C，另外還有 M 個。」
    - A listed tab has a saved id that the scan is unsure of, and always on the upgrade screen, which gets only the names: *N Claude conversations may not be resumed automatically: a.* / 「N 個 Claude 對話可能無法自動接回：A。」
    - The second pair and the Chinese「，另外還有 M 個」ending were approved by the user on 2026-12-20.
  - The check timed out or could not ask: *Rusterm could not check the Claude conversations. Some may not be resumed automatically.* / 「無法確認 Claude 對話，有些可能無法自動接回。」. The user decides.
  - A click on the button checks again. It goes on when nothing is wrong or the answer is the one already shown; otherwise it shows the new answer.
  - In the running window this is `Sessions::begin_claude_scan`; each changed tab is applied as after a wake before anything is saved or stopped. A tab counts as not resumable when it runs Claude and has no saved id, or the scan is unsure of it.
  - On the upgrade screen that meets an older rustermd it is `claude_scan::save_claude_ids`, on a background thread, when the confirmation opens and again on the click.
  - The `agy` tabs that will not come back have a line of their own below this one ([agy.md](agy.md), #412): *N agy conversations have no saved id and cannot be resumed automatically: a, b, c and M more.* / 「N 個 agy 對話沒有存到 id，無法自動接回：a、b、c，還有 M 個。」. It comes from what the window holds, so it needs no look.
- **One conversation, one tab.** When the scan is sure that a conversation runs in tab A, no other tab keeps its id: tab B takes its own, or none. B keeps it while the window cannot tell what B runs (not scanned yet, resuming, or showing the same conversation).
- **Closing the window.** ⌘Q *僅關閉視窗* closes at once: the tabs keep running in rustermd, and the periodic scan of the next window saves what is missing.
- **Failures.** A restart that does not start, or a new window whose tabs differ from the saved ones, says why in a line under the tab strip, with *Dismiss*.

## One restart, and tabs that are written before a stop

- **One at a time.** The old window takes an exclusive lock on `restart.lock` in the channel folder before the handoff and keeps it until its process ends. A second restart is refused while it is held; the kernel releases it after a crash. The new window goes on only when the old process is gone *and* the lock is free, as `ps` can also fail. A window that cannot read its own start time does not restart.
- **Only this app.** The restart and the update check accept only `<bundle>.app/Contents/MacOS/<exe>`, whose `CFBundleIdentifier` is the one of the channel.
- **Written before rustermd stops.** After the look and before ⌘Q stop-all or the update stop-all, the writer of the window writes the newest tabs (file synced, then renamed) off the window thread, waits at most 5 s, and writes again if tabs or ids changed meanwhile. A failed or late write, or a writer that has ended, stops nothing: the dialog says why. The next press tries again and then stops. On the upgrade screen a look that cannot use the saved file is said the same way.

### When the disk does not answer before a stop (#298)

Where a conversation went on is read from the transcripts on a thread ([window-and-rustermd.md](window-and-rustermd.md#the-conversation-of-a-tab-298)). Before "Stop all" and the update, the look waits for these answers too, within the same 5 s. Without them it ends like any look that ran out of time: *Rusterm could not check the Claude conversations. Some may not be resumed automatically.* Nothing stops until the user presses again.

If the user goes on, the shells end, and no later window can see again what ran in them. So the file gets the conversation that was **seen last** as the one of the tab, and the one that the tab **waited for** goes on waiting (decided on 2026-12-25). An answer that comes before the file is written, or while it is written, still counts. When the stop is called off or fails, the tab keeps its ids and goes on waiting for the answer.

The tab waits for X, and Y is seen in it:

| The tab's own | With the answer | Without it |
|---|---|---|
| none | Y; X waits only if it did not go on in Y | Y, and X waits: nothing is lost |
| A, and Y *is* X | X; A waits only if it did not go on in X | X, and A waits: nothing is lost |
| A, and X did not go on in Y | Y, and X waits | the same |
| A, and X went on in Y | Y, and A waits | Y, and X waits: **the tab forgets A** |

The last row is the one case that is worse. The file has room for two conversations, and nothing says without the disk which one can go. A is still in the list of conversations of its folder. The same choice is made for a change that has waited 60 s, for the first of more than 32 changes, and for a closed tab that comes back with a new shell before the answer. It is one function for all of them, and for the decision with the answer (`decide` in `src/resume_look.rs`): a transcript that is not known counts as "it went on nowhere".

A quit or a restart that leaves the tabs running is different: the file keeps the ids that the tab had (A, and X), because the next window sees Y again and asks then. A limit: when the disk is late by more than the 0.9 s that it has then, and Y or `rustermd` ends or the Mac restarts before the next window, that window cannot see Y. Then Y is in no tab, and when the shell still runs, A goes as after any Claude that ended.

New sentences, approved by the user on 2026-12-20, as was stopping on the second press when the write still fails:

- 「分頁資料沒有存到（<原因>）。停止後，分頁和 Claude 對話可能無法接回。」
- *Rusterm could not save the tabs (<reason>). Tabs and Claude conversations may not come back.*
- *The tabs were stopped. Open Rusterm again to resume them.* (after *This window stays open.* when rustermd was stopped and the restart did not go on)
- *Rusterm cannot read when its own process started, so it does not restart. Try again.*
- *The installed app is not this Rusterm.*

## Closed tabs stay closed (#291)

A tab closed with `⌘W` or `tab close` keeps its terminal for 60 s, so that `⌘⇧T` can take it back. `rustermd` knows nothing of the close until then. A window that ended within that time left the terminal running, and the next window showed every terminal that no list has: the closed tab came back at the end of its workspace, with its Claude running, and `rusterm restart` said that the tabs differ.

- **A window that ends in order** ends the terminals of its closed tabs first. It waits for `rustermd` for 1 s at the most, together with the last layout and what was typed. When that `rustermd` has ended, it ends none: another one at the same socket has other tabs with the same numbers. That holds [before the window has noticed it](window-and-rustermd.md#only-the-rustermd-with-the-tabs-gets-a-request-of-a-tab-378) too, and for every other close: the terminals of a `rustermd` ended with it, so a tab that is closed leaves the window and nothing is sent to the new one.
- **A window that crashes, or a close that did not get out in time.** The snapshot in the layout names the closed tabs (`closed_tabs`), each with its tab id and the number of its terminal. The next window ends those terminals before it attaches the others. The names are in the snapshot, because a `rustermd` that already runs keeps the snapshot whole and drops a field of the layout that it does not know. An older window ignores them.
- **Only what is known to be closed is ended.** Number and tab id of the terminal are both those of a closed tab, no tab of the layout has that terminal, and neither the layout nor the saved file has the tab open. The tab id alone is not enough: two terminals can have the same one, and only one of them was closed. Every other terminal that no list has is shown as before: one without a tab id, one that the CLI opened, all of them when there is no layout.
- **Ending them has 1 s together**, on [the thread that asks for the tabs](window-and-rustermd.md#a-picture-before-the-answers-352) and before they are shown, and stops at the first error. A closed tab whose terminal was not ended by then is shown, so nothing runs unseen.
- **The list of closed tabs does not outlive the window.** After a restart `tab reopen` does not bring back a tab that was closed before it, also within the 60 s.
- **The check of the restart** stays exact: the same tab ids as before. A closed tab is in neither set.

### Two terminals with one tab id

This can happen, for example when an answer of `rustermd` was lost. `rustermd` keeps the tab id that a terminal was started with, so the layout and the numbers of the terminals decide, not that id:

- A tab gets the terminal that the layout names for it. Only a tab whose terminal is gone takes another one by its tab id: the newest that still runs, and never one that the layout names for another tab.
- A terminal that is left over is shown as a tab of its own with a new tab id. When a list has two tabs with one id, as an older window saved it, each keeps its terminal, name and pin, and the second one gets a new id. So a tab id never names two tabs, and what is typed for one tab never goes to the other.
- The new id is named on stderr, with the numbers of both terminals. The restart that finds such a terminal says once that the tabs differ.

A window that has ended the terminals of its closed tabs and stays open all the same reopens such a tab as after the 60 s: in a new shell, with the resume. A restart that does not start ends nothing.

Limits:

- A tab that is reopened right before a crash can still be named as closed, and its terminal is then ended. The layout without the name is sent when the reopening begins, before the tab is shown and without a delay, so this takes a crash within the time of that one message (about a millisecond, longer when `rustermd` is late).
- When `rustermd` takes longer than the 1 s, the terminal that it was asked to end last is shown and can still end a little later.
- After a crash, a closed tab comes back when it had got a new tab id, because its terminal still has the old one.
- A closed tab comes back when neither the close nor a layout with its name reached `rustermd`, and after a crash before the file was written (at most 1 s after the close).

## Conversations while tabs resume

A tab is *resuming* from the moment `--resume` is asked for its conversation until a Claude is seen in it (by a look or by its own status report) or its shell ends. A resuming tab keeps its id and name, also when the command is missing or fails and when its shell could not start. The state is saved (`resume_pending`), so a window that is closed or restarted meanwhile does not take the absence of Claude for an end of the conversation.

What else removes an id or a name: the shell of the tab ends (not by a stop); a look or a wake finds a plain shell, not resuming, without a status report (after what was seen before it is [decided](window-and-rustermd.md#the-conversation-of-a-tab-298)); another tab is seen to run the same conversation (a tab that has no shell keeps its name then, and waits for the conversation; a tab that waits goes on waiting); the upgrade screen, for the same reason; closing the tab (reopening brings it back); an id that is not well formed, on load.

The update check runs the installed program only after no staging file is left and the signature holds, and it keeps the answer while `Info.plist` and the executable stay as they are.

## One conversation, one resume

A saved state can hold one Claude session id in two tabs (an older Hangar could save a wrong one). Only one of them resumes it. In this order: a tab whose shell still runs; a tab that was not still resuming; the first in the window (profile, workspace, tab). Names are not used: the window does not know the name of a conversation before it resumed, so a saved name cannot say which tab is right. The others start a plain shell and keep name and pin, without the id; the reason is logged. When the tab that keeps it is a running shell in which no Claude is seen, or one whose shell has ended, it can let the id go: its resume did not work, or its Claude ended while the window was closed. Then a saved tab does not lose the id but waits for it (#125, decided by the tests in `resume_once_tests.rs`); a conversation of its own that it waited for is the one it has meanwhile. The same holds for a reopened closed tab whose conversation an open tab holds. A stop names the tabs that would not get theirs, and so does the upgrade screen.

A resuming tab does not stop being one because the user works in its shell: see #125.

## A conversation in two tabs (#291)

Design approved by the owner on 2026-12-27: [the tab](https://claude.ai/artifact/1hWafRMdBVZFFcFcoskNNy#artboard-Next-two-tabs), [the other states](https://claude.ai/artifact/1hWafRMdBVZFFcFcoskNNy#artboard-Next-two-tabs-states), [a narrow window](https://claude.ai/artifact/1hWafRMdBVZFFcFcoskNNy#artboard-Next-two-tabs-narrow). Rusterm says it and offers to go there. It closes and stops nothing, and no tab loses a conversation through it. The notice is the bar of [rename.md 5.1](rename.md#51-the-notice-in-a-tab-whose-conversation-was-not-resumed), in the same place; it takes no key and does not move the keyboard.

**In each tab that has it.** A tab *has* a conversation here when its shell runs, the program in it is Claude or `agy` and the tab holds the id of the conversation. The title names `agy` in place of Claude for its conversations. A tab that is not started, whose shell ended or that only waits for the conversation does not count. A tab of another workspace or profile counts. It is a comparison of what the window holds already: no process and no file is looked at for it (`src/two_tabs.rs`). Agents are told apart, so that the same id of another kind of agent is another conversation ([#412](https://github.com/chrischeng-c4/rusterm/issues/412)).

| | Text |
|---|---|
| Title | "This tab’s Claude conversation is also open in another tab" |
| Text | "Tab “X” has it too. What you write in one does not appear in the other." |
| The other tab is in another workspace | "Tab “X” in workspace “W” has it too. …" |
| … in another profile | "Tab “X” in workspace “W” of profile “P” has it too. …" |
| More than one other tab | "Tab “X” and 2 more tabs have it too. …" |
| Buttons | "Go to that tab", and the X |

- **A name is cut at its end** when it is longer than 23 characters, so that the text has one line at the usual width.
- **More than one other tab:** the tabs are taken in the order of their tab ids, and each names the next one, the last the first. So "Go to that tab" leads through all of them, whatever the sidebar is sorted by.
- **It goes by itself** when only one tab still has the conversation.
- **The X** hides it in this tab until the conversation, or the set of tabs that have it, changes. This is kept for the run of the window only.
- The names are shown in the window only. No log has them.

**In a shell that was left behind.** A tab that waits for a conversation, or gave it up at the start because another tab got it, says so with the name of that tab: "This tab’s Claude conversation is open in another tab", "It was not opened a second time. Tab “X” has it.", with "Go to that tab", "Check again" and the X. "Has it" means here that the tab holds the id, also one that is not started yet, and also under the id that the conversation went on with. When no tab of Rusterm holds it, the notice says as before that it is open somewhere else. The tab that gave the id up gets the notice as one that "Resume" of the Inspector asked for: it is not saved, it goes when the tab has a conversation of its own and does not come back after that, and it does not change what a message to the tab is told. A closed tab that is reopened and gives its conversation up gets none.

## The effort of a resumed conversation (#384)

Claude Code keeps the model of a conversation over `--resume`, but not the effort: it takes the level that its settings hold for the model. So Rusterm says it: the line that it types is `claude --resume <id> --effort <level>`, for every way to resume (the start of the window, the first look at a tab, a message to a tab that is not started, a reopened tab, and the button in the notice or the Inspector).

- **Where the level comes from.** What the Inspector shows ([context-usage.md](context-usage.md)): the status of Claude Code, else the last answer of the conversation. So a level set with `/effort` counts as soon as one of them shows it. It is read for every tab in which Claude runs, not only for the tabs that are shown. The conversation file of a tab that the Inspector does not show is read only when the status says nothing.
- **An older answer changes nothing.** Without a status, the file can still hold the answer from before `/effort`. So an answer that is there when Rusterm begins to read the file only fills an empty place. One that comes later replaces or removes the level. Which one is later is told by its id, not by its level.
- **What is kept.** The last level of each conversation that a tab holds, its own and one that it waits for, in the field `claude_efforts` of the tab (`{"<conversation id>": "medium"}`). It is kept over a restart of the window and of `rustermd`, and with a closed tab that is reopened. An older version ignores the field, and drops it when it writes the file. A file without it is read.
- **Only the conversation it belongs to.** Another conversation in the same tab starts with no level.
- **Without a level** the line is as before. That is so when nothing was seen yet, when the model has no levels, and when the word is not one of `low`, `medium`, `high`, `xhigh`, `max` (`src/effort.rs`). Only a word of this list reaches the command line, also when the file was changed by hand.
- **Limits.** The command that a notice shows for you to copy and run yourself has no `--effort`, and neither has the line that the move back to the old app prints. A level that changed after the last status and the last answer, for example `/effort` without either, is not seen. A level that changed while the window was closed, or otherwise without a record that Rusterm saw, counts from the next answer on. Whether ultracode, which is also a setting of a session, is lost in the same way was not looked at.

## Resume a tab when it is first shown (#217)

Design approved by the owner on 2026-12-23, with the artboards [tab strip, tab list and sidebar](https://claude.ai/artifact/1hWafRMdBVZFFcFcoskNNy#artboard-Next-resume-tab-list), [the first look](https://claude.ai/artifact/1hWafRMdBVZFFcFcoskNNy#artboard-Next-resume-first-look) and [tabs that start at once, and the CLI](https://claude.ai/artifact/1hWafRMdBVZFFcFcoskNNy#artboard-Next-resume-at-once-cli).

- At the start, only the shown tab and the pinned tabs start. A tab that still runs in `rustermd` is attached as before. Every other Claude tab is **not started**: it keeps its name, folder, pin and conversation id. A plain shell tab starts when it is shown, as before, and looks as before.
- Such a tab has a moon icon and a dimmer name, is named `Not started` for screen readers and in `tab list`, and counts in no status of the sidebar. ⌘J does not stop at it.
- Showing it starts it once. The terminal area says `Starting this tab…` until the resume line is in the shell and the shell has written something, and keys typed then go nowhere: a key before the line would stop the resume. (A tab without a conversation keeps them, see [window-and-rustermd.md](window-and-rustermd.md#new-tabs-by-mouse-or-key-part-b2).) When the conversation is not resumed, the shell is shown at once, with the notice. A plain shell shows the first line only while it is asked for. The context row does not change.
- The resume checks (a conversation that may still run, one that another tab has) are made when the tab starts, and not at the start of the window. When two saved tabs have the same conversation, the window still decides at its start which one keeps it. When the conversation of such a tab is opened in another tab meanwhile, the tab keeps its name and waits for it: at its start it gets the conversation, or says that it is still open somewhere else. A tab that waits for a conversation keeps its id as long as another tab has it, also over a restart, so the conversation is not lost when the other tab is closed. The guard asks before each resume, so it still runs in one tab only. A tab that has a conversation of its own and waits for another one resumes its own when the other one was used later ([rename.md](rename.md), 4.6) and another tab has it, it still runs, or it cannot be told whether it does ([#257](https://github.com/chrischeng-c4/rusterm/issues/257)); it goes on waiting. The same holds when the other one was free at the first look and is not at the second one, because somebody still writes it.
- It has no session number (`#-` in `tab list`), so its name or its tab id addresses it (`tab focus docs-site`, `tab focus <uuid>`). `tab focus` starts it, and so does `tab open --reuse` for its folder when no tab that runs is there; with `--cmd` that is refused, because the text would come before the resume line. `tab close`, `tab pin` and `tab move` do not. `tab read` answers `tab '<name>' has not started`. `tab send` and `msg send` start it, see below. `msg send @all` skips such tabs and says how many. No Auto-Ask. `ws discover` and the tab picker know its folder as open, and the picker shows the tab. A command for a tab of a profile that is not in view does not start the selected tab of that profile.
- A workspace with such a tab is not closed without the question, and a profile with one is not removed: the conversations would be lost. A tab that is starting counts too. So it does when the window is closed: `rustermd` may start its shell already, and the question comes as before.
- A tab that is not started cannot take messages of other Claude sessions: no `claude` runs in it, so they do not find it. Only what comes through Rusterm (`tab send`, `msg send` and the MCP tools) reaches it.

**What is saved.** The file has no new field, so an older version reads it and resumes every tab, as it always did. A tab that was never started is written as it was read, with the status and the summary of its last run. While it waits, the window keeps that status aside and gives it back when the tab starts. "Not started" is not saved: after "Stop all", an update or a crash, every tab that does not run is not started again.

**The branch** is not in the file. The window reads it from the checkout of the saved folder, on a thread of its own, so the lists show what is checked out there now.

**The start of a tab** does not wait on the thread of the window (see [window-and-rustermd.md](window-and-rustermd.md)). A worker asks `rustermd` for the shell and the window attaches the answer. Then the resume guard looks, on its own thread, and types the line. A tab that is closed while its shell starts is not opened again: its shell is closed when it arrives, unless somebody has typed into it. The same holds when the tab was opened again meanwhile and has another shell. A window without `rustermd` starts the shell at once, in the window. When a window ends between the shell and the resume line, the next one finds a shell with nothing typed into it and a tab that is still resuming: it makes the checks and types the line. The line counts as input, so it is not typed twice. The shell must also show an empty prompt, because a text of `tab send` does not count as input. The prompt is looked at again after the transcript was watched, right before the line. A shell without prompt marks stays a plain shell: a window that finds it again types nothing either, so its tab resumes only once it starts with a new shell, after this one was stopped (by `Stop all` or a restart of the computer). If the shell ends by itself, as with `exit`, the tab forgets the conversation. A limit: a window that is killed within the moment between the start of a tab and the save of its state leaves a tab that is not known to be resuming.

**Pinned tabs start in groups of 4.** The shown tab is asked for first, and the first group right after it. The groups follow the order of the sidebar and the tab strip, first in the profile that is in view and then in the others. Pinned tabs of a profile that is not in view start too; its selected tab starts when the profile is shown. The next group starts when each tab of the group is through, or after 10 s. A tab is through when

- Claude Code has reported its state in the new shell (OSC 7501). This is what **ready** means;
- its conversation is not resumed: another tab has it, or it may still run. The tab says so in its notice, as before;
- its shell could not start, or has ended;
- it was closed or unpinned.

A tab that is closed or unpinned while it waits for its group is taken out. Pinning a tab that is not started does not start it. A pinned tab that is shown starts at once.

**The report after the move from the old app** is shown while the first tabs start, and its numbers follow them: a conversation counts as resumed when its line is in the shell. Tabs that are not started count as open, and in no other number.

**A shell that cannot start** leaves the conversation id and the name in the tab. `Try again` starts it as the first look does. Such a tab counts its session number from the top down, as a temporary TTY tab does: `rustermd` gives the next number to the next shell.

Why 4: each resume loads its conversation and starts its helper programs, and starting all of them at once is what #217 removes (108 `claude` processes within 5 minutes). Four at a time keeps that short on a Mac with many cores, and 12 pinned tabs still start within three groups.

**Text or a message for a tab that is not started** (owner, 2026-12-23: start it, then send; second pull request). The tab starts in the background and the view does not move. Rusterm holds the text until Claude is ready, and never types it into the shell. 60 s after the start without that report, the text is dropped and recorded as failed. The same holds for a tab that was reopened, also while `tab reopen` still waits for its shell and only its tab id names it, for a shell that an earlier window left before or after the resume line, and after "Resume" was pressed in the notice or in the Inspector. The command answers at once, because a control request has 15 s.

- The same holds for a tab whose start is on its way, whoever asked for it: until Claude Code has reported, its terminal is a shell. Several texts keep their order.
- When Claude has reported, the text goes the way of every message ([message-and-draft.md](message-and-draft.md)). What can pass by itself, such as a question that waits, is tried again until the 60 s are over.
- **Between two held texts** Rusterm looks whether Claude Code is still there, because the text before can have ended it (`/exit`, Ctrl+D), and a Claude that shuts down can show its input box for a moment longer. What the text said does not matter. A view that the user has scrolled up goes to the bottom for it, as for every message. The next text starts at once when Claude works now and did not in the last look before the Enter of that text, or before the keys of a `--no-enter` ([#326](https://github.com/chrischeng-c4/rusterm/issues/326)): then it began to work since. An older look does not count, because Claude can have begun in between, for example when the user has just answered a question. Many commands, such as `/clear`, bring no report. Then, and when Claude worked before that already or neither was typed, its input box and its report must stay there for 2 s without a break. When Claude has ended, the text fails. When the box does not come back, or a question stays open, the text fails at the end of the 60 s, or after 4 s when that is later.
- A text that comes after the 60 s is refused at once (`Claude has not reported in this tab; look at it first`), as long as the resume is still pending. A Claude that reports nothing but is seen by its session file gets its texts as before.
- A report that was in the tab before "Resume" was pressed says nothing about the new Claude, also after the 60 s: the text is refused until the session file shows the new one.
- When the conversation was not resumed, a text is refused, and Rusterm remembers why for this shell (#258). The cases:
  - The tab has a notice: `its conversation was not resumed, and the notice in the tab says why; look at it first`.
  - Another tab has got the conversation, also while this one was closed, so this one has no notice and no id any more: `its conversation was not resumed, because another tab has it; look at it first`.
  - An earlier window left the shell, and it shows no empty prompt, for example because it marks none: `its conversation was not resumed, because its shell shows no empty prompt; run claude --resume in the tab and wait until it is ready`. This is known after about 5 s, and a text that waits is dropped then, not after 60 s.
  - "Resume" was pressed in the Inspector and its line was not typed, for example because the prompt was not empty by then: `its conversation was not resumed`.
- **The refusal ends** when a Claude runs in the tab, when its shell ends, when "Resume" is pressed, when the user dismisses the notice, or when the user types in the tab. After the last two it is a plain shell and gets texts as one. What was typed before the tab was asked to resume does not count, and a report that an earlier Claude left does not end it.
- **After a restart of the window** the reason is not known any more; it is not saved. A tab that waits for a conversation is asked about again and gets its notice again; there, anything that was ever typed in the shell counts. A shell without an empty prompt is looked at again when nothing was typed in it, and refuses again. When something was typed, it can have been the resume line, so its texts wait 60 s and are then refused until a Claude runs in it or the shell ends. A tab whose conversation another tab has got was saved without the id, so it is a plain shell. So is a tab with the report of an earlier Claude whose new Claude has not come by then.
- A tab in which "Resume" was pressed is not ready until the press is answered: the line is typed and Claude reports, or the guard refuses. A report that an earlier Claude left in the tab does not count. When there was one, the new Claude must also be seen by its session file. The 60 s still end this wait.
- **A held text is for its reporting agent only (#532).** Rather than duplicating a flow for `agy`, the same rule covers every agent that reports via OSC 7501 (`Claude Code`, `agy`, and future `codex` under #443). `Claude Code` keeps `For::Claude` and `For::ClaudeKeys` unchanged. Any other reporting agent uses `For::Agent(program)` and `For::AgentKeys { program, enter }`, checked against the OSC 7501 `app` and (when `rustermd` reports it) `status.job` matching the foreground job. A held text pins its target agent when it is accepted (except while a tab holds both a Claude and an `agy` conversation and has not yet picked one), and `Awaits` remembers that agent as a fallback while per-text failure reasons prefer each text's own `held.target` (for `AgentEnded`, `AgentDoesNotReport`, and `Now::Late`). When delivery returns `Why::Ended` for `For::Agent` or `For::AgentKeys`, the reason says that the agent ended or could not be confirmed in front (or the tab was closed), rather than claiming it ended when it may still be alive and unrecognized. When a held text for a non-Claude reporting agent fails with `Why::NotShown` (leaving an unconfirmed draft in the input box), remaining held keys and texts for that tab are dropped and recorded as failed instead of being typed into the draft. If the tab switches to another agent while waiting, or between retries in `deliver::attempt`, the held text fails instead of entering the other agent's path. A report left behind by an earlier job or a plain shell prompt does not count as ready; for an existing shell with an old report, a non-Claude agent becomes ready only once a different non-shell foreground job reports for that agent while the live foreground check confirms it is not a shell or another agent (a cached `agy` conversation lock does not count). **Open limit on older `rustermd` and missing `old_job`:** when `rustermd` does not report `status.job` (or `old_job` is `None`), `has_fresh_agent` stays `false` for an existing shell that retains an old non-Claude report. That has two paths after 60 s: without a seen conversation lock (or when waiting texts are still queued), `Now::Late` drops waiting texts and keeps `awaited` refusing new texts without checking `user_keys`; with a seen conversation lock and no queued texts (`awaits.texts.is_empty()`), `look_for_claude` returns `AgentDoesNotReport` (`"agy does not report"`), which inserts a `Refusal` that a key of the user (`user_keys`) does lift. Between two held texts, `deliver::outlived` applies the same live foreground check for the expected agent. Right before pasting and again right before pressing Enter (and between writes after a pause in `deliver_agent::keys`), `deliver_agent` re-checks that the expected agent is still in front: (1) if the foreground process is a shell (`sh`, `bash`, `zsh`, `fish`, `dash`, `csh`, `tcsh`, `ksh`, `nu`, `rush`, `rush-agent`, `login`, or leading `-`), refuse; (2) if the foreground job cannot be determined or the process has ended, refuse; (3) if both `status.job` and `front_job` exist and differ, refuse; (4) if the foreground process is a recognized agent, send only when it matches the recipient (including when launched under a recognized wrapper for that agent); (5) if the foreground process is a non-shell process whose name is not recognized (`Front::Other`, such as a wrapper, renamed binary, or test stand-in), held texts (`For::Agent`, `For::AgentKeys`) require `status.job` to exist and equal `front_job`, while normal messages (`For::Anyone`) keep the existing behavior and still send when the report is valid and the input box is readable. **Open limit (window-to-daemon gap and shared process group):** between the last foreground check in the window (`tab-input` worker thread) and the actual PTY `write()` inside `rustermd`, there is a Unix socket round-trip and the daemon's write queue; and matching process group ID alone does not prove the agent still lives, because another program in the same process group can take the terminal. Closing both requires a check inside `rustermd` and is tracked in a separate issue. Only real typing, input methods, and paste count in `SessionTransport::user_keys`, separate from `user_input_seq`: mouse reports (click, drag, hover, release, cancel, wheel) use `write_wheel` and never increment `user_keys`, nor do resume lines typed by Rusterm (`type_untouched`, `type_at_prompt`), control input, or delivered messages, so none of them lift a refusal even when replies arrive late or out of order. `user_input_seq == 0` stays only for the post-restart check when no in-window baseline exists. Any failure while the shell stays alive (`NotResumed` or `WillNotCome`) leaves a refusal so the next message never enters the shell. When the agent ends or does not report in time, the failure and refusal messages name that agent (`agy`, `codex`, or `Claude`).
- **Why held texts stay in `held_text` instead of handing off to `msg_queue`.** Keeping `held_text` is smaller and avoids a second handoff seam between two state machines. It also handles `tab send` (`--no-enter`, `--paste`) and keeps held texts unpersisted. Order stays strict FIFO because `text_must_wait` keeps new `msg send` calls waiting in `held_text` until `awaited` drains, and `typing` serializes delivery so each text is attempted at most once and never typed into a shell.
- Held keys (`--no-enter`, or Enter alone) wait until there is an input box and no question: they would answer it. Several lines need an empty box, see [message-and-draft.md](message-and-draft.md).
- 50 texts can wait for one tab. The next one is refused.
- When the tab is closed while a text waits for that, the text fails, although the shell runs on until the close cannot be undone any more.
- A limit: the first key of the user ends a refusal, also when it begins the line `claude --resume`. A text that comes before that Claude reports goes into the shell, so the refusal says to wait.
- A limit: a Claude that shuts down and shows its box for more than 2 s, one that begins to work in the milliseconds between the last look and the Enter that ends it, or one that ends between the last look and the text, can leave the text to the shell. A text that is sent when none is held goes the way of every message, without the 2 s.
- The text is dropped at once when the agent will not come: the conversation is not resumed, the shell does not start or ends, or the tab is closed.
- `msg history` has each held message from the start on, with the status `starting`, then `delivered` or `failed` with the reason. A held `tab send` is in it only when it failed, because nobody hears of that otherwise. A failure is in the log too, without the text.
- **How the sender learns of a failure after `starting` (minimal approach, no new screen).** Because a control request times out after 15 s and starting an agent may take up to 60 s, `msg send` still answers `starting` immediately with the message `id`. The sender polls `msg history` with that `id` until `status` becomes `delivered` or `failed` (with `reason`). No toast, banner, or desktop notification is added here; any visible UI would require design approval first. A small CLI convenience such as `msg wait <id>` or a hint field on the `starting` reply is left for a separate decision.
- Held texts are not saved. A window that ends, by a close, by either choice of the quit dialog or by a restart, drops them, with one line in the log for each, without the text.
