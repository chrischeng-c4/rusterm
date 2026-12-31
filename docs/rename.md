> Historical record (0.7.1 rename migration). Kept as written; do not treat as current behavior.

# Rename: Hangar becomes Rusterm

Epic: #145. Status: **approved**. The review has passed. The user approved all 20 screens, their texts and the decisions of section 9 on 2026-12-20. No question is open.

State on 2026-12-22: the switch (pull request 9 of section 7) is merged, Rusterm 0.7.1 is released, and the documents use the new name (10). This text keeps the tense in which it was approved.

The app becomes **Rusterm**, the command **`rusterm`**, the background program **`rustermd`**. The old command gets no alias. The first version is 0.7.1, together with rush 0.7.1. "v0.7.0" below always means the released **rush** v0.7.0; there is no release of Hangar 0.7.0.

## 1. Names shared with rush

This section is the contract between this repository and rush ([rush#157](https://github.com/chrischeng-c4/rush/issues/157)). Both sides use exactly these names.

### 1.1 Names

| What | Old | New | Who writes it | Who reads it |
|---|---|---|---|---|
| Session number | `HANGAR_SESSION_ID` | `RUSTERM_SESSION_ID` | app | rush, CLI |
| Control socket | `HANGAR_SOCKET` | `RUSTERM_SOCKET` | app | rush (only: is it set), CLI |
| Text for the agent | `HANGAR_AGENT_BRIEF` | `RUSTERM_AGENT_BRIEF` | app | rush |
| Switch that turns the text off (`0`) | `HANGAR_AGENT_CONTEXT` | `RUSTERM_AGENT_CONTEXT` | user | rush |
| Runtime folder, `--dir` and `RUSH_DAEMON_DIR` | `/tmp/hangar-rush-<uid>` (before 0.6.0), `~/Library/Application Support/hangar/rush` (from 0.6.0) | `~/Library/Application Support/rusterm/rush` | app | rush |
| The same, when the socket path is longer than 103 bytes | `~/.hangar/rush` | `~/.rusterm/rush` | app | rush |
| Shims, `RUSH_SHIM_DIR` | `<old runtime folder>/shims` | `~/.rusterm/rush/shims` (up to 0.9.2: below the runtime folder, see [rush-runtime.md](rush-runtime.md)) | app | rush, Claude Code |
| State folder of the daemon | `~/Library/Application Support/Rush/hangar` (for the `/tmp` folder), `<runtime folder>/state` (for all others) | `<runtime folder>/state`, so `~/Library/Application Support/rusterm/rush/state` | rush daemon | rush daemon |
| Preview channel | `hangar-preview` in the paths above | `rusterm-preview` in the paths above | app | rush |

Not changed: `RUSH_DAEMON_DIR`, `RUSH_SHIM_DIR`, `RUSH_LOGIN_SHELL`, `CLAUDE_CODE_SHELL_PREFIX`, `SHELL`, the names of the four shims, the files in the runtime folder, `protocol_version` 2 and the state schema 1.

**Two names are deliberately not created:** `/tmp/rusterm-rush-<uid>` and `Application Support/Rush/rusterm`. The app has passed its own `--dir` since 0.6.0, and rush then keeps the state in `<dir>/state`. A new special case in rush would be a second place for the same data. rush knows the old `/tmp` name only to serve an old installation.

### 1.2 Which set rush uses

1. The new set is **complete** when `RUSTERM_SESSION_ID` and `RUSTERM_SOCKET` are both set and not empty. The other two are optional, as today: without a brief rush uses its built-in text, without the switch the text is on.
2. A complete new set is used alone. No `HANGAR_*` value is read, not even for a missing optional one.
3. Otherwise the old set is used, with the rules of v0.7.0. No `RUSTERM_*` value is read then. If the old set is not complete either, rush behaves like v0.7.0 without a window: no text for the agent, and both `*_AGENT_BRIEF` variables stay as they are.
4. Both `RUSTERM_AGENT_BRIEF` and `HANGAR_AGENT_BRIEF` are removed from the environment of child programs when either set is used, and only then.
5. The number in `*_SESSION_ID` must be a whole number for the agent text. For telemetry any value that is not empty is accepted, as in v0.7.0.

The app writes the whole new set and never an old name. `rusterm` and `rustermd` remove every inherited `HANGAR_*` variable at their start, before any thread runs, and drop old shim folders from `PATH`, `RUSH_SHIM_DIR` and `CLAUDE_CODE_SHELL_PREFIX`. A Rusterm that is started from an old tab therefore gives none of it to a new tab.

### 1.3 The state of the old daemon

The **rush daemon** takes over the old state, not the app: the lock, the schema check and the atomic write are in the daemon. The **app** says where the old state is, because only the app knows which channel it replaces:

    rush --daemon --dir <new runtime folder> --import-state <folder>

- `<folder>` is an old state folder (`state.json`) or an old runtime folder that has only `stats.json`. The app gives the place that the old daemon **really uses**, derived from the runtime folder of the daemon that answers. Only when no old daemon runs it takes the newest of `~/Library/Application Support/hangar/rush/state`, `~/Library/Application Support/Rush/hangar` and `/tmp/hangar-rush-<uid>`. "The first that exists" could be an outdated one.
- The daemon imports only when its own state folder has no `state.json` and no `state.previous.json`, and its runtime folder has no `stats.json` of its own.
- It **copies**. It never writes to, renames or removes the old files. It may create the lock file that it needs there.
- The source must belong to the user, must not be a symbolic link and must not be writable for others. If not, the result is `invalid`.
- It holds the old lock while it reads (`state.lock`; for a runtime folder `daemon.lock`). If the lock is taken, the old daemon still runs.
- The history is written first and `state.json` last, as the mark that the import is complete. After an interruption the import runs again and counts nothing twice.
- An explicit `--gate-limit` wins over the imported limit.
- A problem of the **source** is not a failed start: the daemon starts with an empty state, says it once on stderr, and reports `"import":"ok" | "none" | "locked" | "invalid"` in `status`. A damaged state of its **own** still fails the start, as today.
- `locked` is final: after a start with an empty state there is a `state.json`, so nothing is imported later. To keep the records, the old daemon must stop **before** the new one starts (section 4.5).

When records are lost, the last screen of the move says it in one gray line (section 5). There is no dialog.

What is at stake is small: counters, history and the gate limit. It never blocks a tab or the move.

rush 0.7.0 ends with code 2 on an unknown option. The app passes `--import-state` only to a rush that reports version 0.7.1 or newer.

### 1.4 While both exist

- The old rush daemon **does not end with the old hangard**. Nothing in 0.6.2 stops it, and a daemon without `build` and `protocol_version` in `status` (protocol 1, "old", not an error; a daemon with protocol 2 says so in `build.protocol_version`, as 0.3.2 and later do) knows no request to stop. Section 4.5 says who stops it.
- Old and new daemon may run at the same time in different runtime folders. They never share a state folder. The limit for heavy commands then counts twice, so the time is kept short.
- The shims of old tabs are links to `~/.local/bin/rush`. After the install they run the new rush with the old set and the old daemon. This must keep working, from `/tmp/hangar-rush-<uid>` too.
- Nobody removes `/tmp/hangar-rush-<uid>` while an old tab runs.
- `rush stats` without `--dir` and `RUSH_DAEMON_DIR` looks for a live daemon in this order: its own default folder, `~/Library/Application Support/rusterm/rush`, `~/.rusterm/rush`, `/tmp/hangar-rush-<uid>`. It never reads two of them together. `~/Library/Application Support/hangar/rush` is left out on purpose: `rush stats --dir` reads it.

## 2. Inventory

"Who depends on it" names what breaks in a **running old installation**, in rush or in a running agent when the name changes. "Nobody" means that only new code reads it. `<uid>` is the user id. Each Preview name follows the same rule with `-preview`.

### 2.1 Product

| What | Old | New | Who depends on it |
|---|---|---|---|
| App | `Hangar.app`, `Hangar Preview.app` in `~/Applications` | `Rusterm.app`, `Rusterm Preview.app` | The old app stays in its place during the move. The link of the old command points into it |
| Bundle id | `com.faberline.hangar`, `….hangar.preview` | `com.faberline.rusterm`, `….rusterm.preview` | macOS privacy grants (section 3) |
| Icon | a prompt sign and three dots | unchanged: it has no letters | Nobody |
| Texts: app menu, window titles, dialogs, notices, errors of the command, notification titles | Hangar, hangard | Rusterm, rustermd | Nobody. The screens of section 5 name Hangar on purpose |
| DMG name | `Hangar…` | `Rusterm…` | Nobody |

### 2.2 Programs

| What | Old | New | Who depends on it |
|---|---|---|---|
| Program and command | `hangar`, `hangar-preview` (the file name selects the channel) | `rusterm`, `rusterm-preview` | Scripts and agents that type `hangar`. There is no alias |
| Link | `~/.local/bin/hangar` | `~/.local/bin/rusterm` | Tabs of the old app, until they stop |
| Background program | `hangard` (a name only: `hangar daemon serve`) | `rustermd` (`rusterm daemon serve`) | Old tabs run in the old one until the move |
| MCP server name | `hangar` | `rusterm` | Registrations that the user made in Claude Code, Codex or agy |
| MCP tools | `hangar_*` (27), `hangar_pipeline_*` (7) | `rusterm_*`, `rusterm_pipeline_*` | Permission lists that name a tool |
| Subcommands | `hangar tty`, `hangar hive`, `hangar msg`, `hangar tab`, … | the same words after `rusterm` | Scripts, agent instructions |
| `--version --json` | `"name":"hangar"`, `hangard_protocol` | `"name":"rusterm"`, `rustermd_protocol` | The install script. The new one reads both |
| Hive test program | `hangar-hive`, `scripts/hive-preview` | `rusterm-hive` | Nobody |

### 2.3 Data

| What | Old | New | Who depends on it |
|---|---|---|---|
| Workspaces, tabs, settings | `~/Library/Application Support/hangar/workspaces.json` (0.6.2: version 1, later builds: version 2) | `…/rusterm/workspaces.json` | The old app, for the way back |
| Files of the restart | `restart.lock`, `restart.json`, `dismissed-build.json` there | the same names in `…/rusterm/` | Nobody. Not copied |
| Profile folders | `~/.hangar/profiles/<id>/{claude,bin}` | `~/.rusterm/profiles/<id>/{claude,bin}` | Running agents of a profile: settings, sign-in and conversations are below `claude` |
| API key of a profile | Keychain, service `com.faberline.hangar.claude-api` | `com.faberline.rusterm.claude-api` | Nobody after the move. Section 3 |
| Preview command folder | `~/.hangar/preview-bin` | `~/.rusterm/preview-bin` | Nobody. Made again |
| Hive storage | `…/hangar/hive`, refs `refs/hangar/hive/<run>` in the user's repositories, worktrees with absolute paths | `…/rusterm/hive`, `refs/rusterm/hive/<run>` | Unfinished Hive runs. Not copied, see below |
| Caches | `~/Library/Caches/hangar/rush`, with the marker `.git/hangar-made` in the clone | `~/Library/Caches/rusterm/rush`, `.git/rusterm-made` | Nobody. Made again; the script never removes a folder without its marker |
| Channel of the Hive test | `~/Library/Application Support/hangar-hive`, runtime folder `hangar-hive` in the user's temporary folder | `rusterm-hive` | Nobody |
| rush: runtime folder, shims, state | section 1.1 | section 1.1 | rush, old tabs |

0.6.2 has no profiles, no Preview channel, no API keys and no Hive. Only builds that were made after it from `main` have them. The move must still handle them.

**Hive is not copied.** It is off by default, and its database, worktrees and refs contain absolute old paths that the user's repositories know. Rusterm starts with an empty Hive. The old storage and refs stay until the user removes them.

### 2.4 Sockets and temporary folders

| What | Old | New | Who depends on it |
|---|---|---|---|
| Background program | `/tmp/hangar-pty-<uid>.sock` | `/tmp/rusterm-pty-<uid>.sock` | Old app, old CLI. Rusterm connects to the old one only for the move |
| Control of the window | `/tmp/hangar-ctl-<uid>.sock` | `/tmp/rusterm-ctl-<uid>.sock` | Commands in old tabs |
| Old rush folder | `/tmp/hangar-rush-<uid>` | none, section 1.1 | Old tabs: `PATH` points to its shims |
| Build and test folders | `/tmp/hangar-bundle.*`, `/tmp/hangar-signing.*`, `.hangar-image.*`, `/tmp/cargo-target/hangar-*` | `rusterm` in the same place | Nobody |
| Half-installed program | `Contents/MacOS/.hangar.tmp.*` | `.rusterm.tmp.*` | The restart code looks for the name (`src/restart.rs`, `src/restart_window.rs`). Script and code change together |

### 2.5 Environment

Each name keeps its ending; only `HANGAR_` becomes `RUSTERM_`.

| What | Names after `HANGAR_` | Who depends on it |
|---|---|---|
| Shared with rush (section 1.1) | `SESSION_ID`, `SOCKET`, `AGENT_BRIEF`, `AGENT_CONTEXT` | rush |
| Set in each tab | `WORKSPACE`, `TAB_ID`, `PTY_SOCKET`; after 0.6.2 also `PROFILE_ID`, `AUTH_SOURCE`, `TAB_SOCKET`, `TAB_PTY_SOCKET`, `CLAUDE` | Programs in old tabs keep the old values until they end |
| Set by the user | `SHELL`, `OPEN_PROGRAM`, `HIVE`, `HIVE_PREVIEW`, `HIVE_HOME`, `VERSION_SKIP_RUSH` | Shell files of the user |
| Hive worker | `HIVE_WORKER` | Nobody |
| Build | `GIT_SHA`, `RUSH_SHA`, `RUSH_TAG`, `WEAVE_VERSION`, `WEAVE_GIT_SHA`, `SURFACE_VERSION`, `SURFACE_GIT_SHA` | CI, the install script |
| Scripts | `DIR`, `TARGET_DIR`, `BIN`, `BIN_STAGE`, `REPORT`, `SIGN_IDENTITY`, `OPENSSL`, `RUSH_CACHE`, `RUSH_LOCK_WAIT` | Whoever sets them by hand |
| Tests | `TEST_ISOLATED_HOME`, `TEST_MARK`, `TEST_ENV_SECRET`, `CLEAN_ENV_CHILD`, `AUTH_TEST_CHILD`, `MARK`, `RACE_ROUNDS`, `FONT_PROBE_MODE` | Nobody |

Also: `TERM_PROGRAM=hangar` and `LC_TERMINAL=hangar`, with their version variables, become `rusterm`. Shell files and tools that compare the value depend on it; rush reads neither.

A user may have set `HANGAR_PTY_SOCKET` to another socket. Rusterm removes the variable and does not find that hangard by its socket, but by its process (4.2, step 2).

Shim folders that are removed from inherited values: `shims` below `~/Library/Application Support/hangar/rush`, `…/hangar-preview/rush`, `~/.hangar/rush`, `/tmp/hangar-rush-*`, and `bin` below `~/.hangar/profiles/<id>`. Today `is_hangar_shims` in `src/rush_bridge.rs` knows only its own folder and the one in `/tmp`.

**A command in an old tab.** `rusterm tab list` there talks to the Rusterm window, because the old variables are removed. A command that means "this tab" fails with "not in a Rusterm tab". It never acts on a tab of Hangar.

### 2.6 Files of other programs

The app writes **no** setting, hook or shell file of Claude Code, Codex, agy or the shell. The helper for an API key goes to Claude Code on the command line (`--settings`, with the absolute path of the program and the hidden command `__claude-key`), not to a file. An old tab loses its key when the old program is removed; 4.8 checks for it. So the rename has nothing to repair there, and what the user wrote is changed by hand (section 6).

### 2.7 Code, scripts and documents

| What | New | Note |
|---|---|---|
| Crate and library `hangar` | `rusterm` | Every integration test imports it |
| Comparisons with a literal channel name (`instance_name() == "hangar-preview"` in `auth.rs`, `build_info.rs`, `lib.rs`, `restart_window.rs`) | from the names module | A missed one would silently treat Preview as stable |
| Types and modules: `Hangar`, `hangard` in names, comments and test names | `Rusterm`, `rustermd` | About 2000 lines in `src` and 1000 in `tests`. Thread names (`hangar-store`, `hangard-*`) are strings, so 9 changes them |
| `scripts/*.sh`, `scripts/hive-preview`, `scripts/rush-migrate.py`, CI job, `rush.pair` | new names | `rush.pair` must be v0.7.1 |
| Signing identity `Hangar Local Signing` | `Rusterm Local Signing` since 2026-12-27 (#458) | Kept at the rename, as a new certificate makes macOS ask for the permissions once more. Changed by the owner when they are asked again anyway: the DMG is signed ad hoc, and 0.9.1 was installed from it without a local signature. The scripts never use or remove the old certificate by themselves |
| `README.md`, `AGENTS.md`, `docs/`, `skills/hangar/` | new names, `skills/rusterm/` | The history stays: closed issues, tags, commit messages |
| `design/*.html`, canvas "Hangar Design" | canvas title "Rusterm Design" | The link stays. In 10, the Current and Next artboards show Rusterm where they name this app, so that the snapshot `design/v0.7.1/` shows 0.7.1 (`docs/design-versions.md`). Archive artboards, the snapshots and the Stitch exports in `design/*.html` and `design/*.png` are history and are not rewritten. The title was set early, on 2026-12-21 (#189); the documents still change in 10 |
| Repository address | `chrischeng-c4/rusterm` | By the user at the release. GitHub redirects the old address as long as no new repository takes the name |

A test keeps the rename complete: it searches all tracked files for the old name and fails outside a short list (the reader of an old installation, this document, the history, the design snapshots in `design/v*/` and the Stitch exports in `design/*.html`).

## 3. What macOS asks again

macOS records the **designated requirement** of an app when the user grants a privacy permission, and compares later versions with it ([TN3127](https://developer.apple.com/documentation/technotes/tn3127-inside-code-signing-requirements)). The requirement of the installed app contains the bundle id and the certificate. With a new bundle id, Rusterm is a different app for macOS, also with the same certificate. An entry of Hangar stays in System Settings and gives Rusterm nothing.

| Permission | What happens | Basis |
|---|---|---|
| Files and folders (Desktop, Documents, Downloads, other volumes) | macOS asks at the first access, also for a program in a tab | TN3127; [folder access](https://developer.apple.com/documentation/bundleresources/information-property-list/nsdesktopfolderusagedescription) |
| Full Disk Access | Never asked. If the user gave it to Hangar, they add Rusterm by hand in System Settings | TN3127 for the grant. That it is never asked is general knowledge, not checked for this document |
| Automation (a program in a tab controls another app) | Asked again for each controlled app | TN3127; [Apple events](https://developer.apple.com/documentation/bundleresources/information-property-list/nsappleeventsusagedescription) |
| Notifications | Nothing new. The app shows them through `osascript`, not under its own bundle id (`src/notify.rs`) | Code |
| Folder picker | Nothing new. `osascript` shows it and controls no other app (`src/sessions.rs`) | Code |
| Changing or deleting other apps ("App Management") | Could be asked if Rusterm itself removed `Hangar.app`. The recommended way avoids it (section 4.8) | [NSUpdateSecurityPolicy](https://developer.apple.com/documentation/bundleresources/information-property-list/nsupdatesecuritypolicy), not tried |
| API key of a profile in the Keychain | The old item trusts the old app. If Rusterm reads it, macOS asks for the user's consent | [Access control lists](https://developer.apple.com/documentation/security/access-control-lists) |

**API keys are not moved, and no Keychain window appears.** Rusterm uses its own service name and never asks for the old item, so macOS has nothing to ask about. The old item stays. A profile that uses an API key has none at first: Claude Code's request for the key fails, with the existing text "API key unavailable. Check Keychain or add a key in Profile settings." The user enters the key again there. The line "Sign in again in each profile that you added." does not say this exactly for an API key, but together with the existing text the user knows what to do, so there is no further text.

**The sign-in of a custom profile belongs to its folder.** A profile runs Claude Code with `CLAUDE_CONFIG_DIR` set to its folder (`src/auth.rs`). Claude Code ties the Keychain entry to that directory, and a session with a different directory reads a different entry ([credential management](https://code.claude.com/docs/en/authentication#credential-management)). A copied profile folder has a new path, so the user signs in once more. The Default profile uses `~/.claude` and is not affected. Section 4.9 says what happens to the conversations.

## 4. The update, step by step

Starting point: app 0.6.2 and its hangard (protocol 1) with many tabs, some pinned, most with a Claude conversation, some conversations in the background. The programs in the tabs have the old variables, shims and command.

### 4.1 Rules

1. Before the user confirms, nothing of the old installation changes and nothing stops.
2. Everything that can fail without stopping a tab happens before the stop.
3. Data is copied, not moved. The content of an old file never changes. Nothing is overwritten: each rename uses `renamex_np` with `RENAME_EXCL`, and a set-aside name that exists gets the next free number (`….2`, `….3`). The final name `workspaces.json` never gets a number: if it exists, the step fails (step 11). `fs::rename` would replace a file without a word.
4. Rusterm does not start rustermd, open a normal window or offer "Open Hangar" before the old hangard is gone.
5. A conversation is resumed only when it is certain that no other process has it. In doubt it is not resumed, its id is kept, and the user is told.
6. Sending `Shutdown` is the point of no return. hangard answers first and then signals **all** its tabs together (`src/daemon.rs` of 0.3.0 and 0.6.2). No tab goes on as a tab. But the old hangard ends before it has made sure that their programs ended, so Rusterm does that (4.2, "The end of the old programs").
7. The old installation is not removed in the same step as the move.

### 4.2 Steps

| # | Step | Detail |
|---|---|---|
| 1 | Install | The script puts `Rusterm.app` and the link `rusterm` beside the old ones, and rush 0.7.1. It does not touch `Hangar.app`, the link `hangar` or the old data. Old tabs then use the new rush with the old set (section 1.4) |
| 2 | First start | Rusterm removes the inherited `HANGAR_*` values (section 1.1) and takes `move.lock` (below). If it has no `workspaces.json`, it looks for the old file, the old sockets **and the old processes** (below), and shows "Rusterm found your Hangar tabs" |
| 3 | Old window | The button stays off while a Hangar window process lives. Rusterm waits for the **process** to end, not only for the socket: 0.6.2 writes its last state when it ends |
| 4 | Press "Stop all and move…" | Rusterm copies the old file to `incoming/`, converts the copy to version 2 and matches its tabs with the sessions of hangard (below) |
| 5 | Check the conversations | The existing check (`save_claude_ids`) runs against the old hangard and writes to the **copy**. It looks in the **old** profile folders (4.6). The copy is synced and read back. The result is in the dialog |
| 6 | Confirm | The user presses "Stop 9 tabs and move". What the dialog said is kept: the number of tabs, the ids, the names of the unsure ones |
| 7 | Copy profiles | Only profiles that the old file names, and only their `claude` folder: `bin` holds links to absolute old paths and is made again at each start of a tab. Copied, synced, read back, compared. A clone needs almost no space on the same APFS volume; on another volume the size is checked first. Rusterm also keeps free space for a second copy of the files that can still change |
| 8 | Set the old file aside | Only when all copies are on the disk and compared. First a byte copy of the old file goes to `original/workspaces-<time>.json` in Rusterm's own folder, synced and read back. Each move writes a new name, with a number if the name exists, and never over the copy of an earlier move. The name of the copy, its checksum and the exact set-aside name go to `move.json`. Then `workspaces.json` gets the name `workspaces.json.moved-to-rusterm`. `original/` is not part of `incoming/`; the move never deletes it |
| 9a | **Last check** | Directly before the stop, again: no old window process, the same hangard (process id and start time), the same sessions, the same ids. Any difference: nothing is stopped. The table below says for each one when the old file gets its name back |
| 9b | Stop the old hangard | First the list of processes (below) goes to `move.json`, with "stop sent", in one synced write. If the list cannot be made or written, nothing is sent: the old file gets its name back, and "Your tabs were not moved" appears. Then `Shutdown` over the socket; its answer is noted as "stop accepted". Rusterm waits up to 30 s until **all processes of the list** are gone, and ends those that are left (below) |
| 10 | Stop the old rush daemon | Section 4.5. A failure here does not stop the move |
| 11 | Commit | Profile files that changed since step 7 are copied again. Last look for an old window or a new hangard. Then `incoming/workspaces.json` is renamed to `workspaces.json`. If that name exists, the step **fails**: nothing is overwritten and no number is added ([Rename-own-file-appeared](https://claude.ai/artifact/1hWafRMdBVZFFcFcoskNNy#artboard-Rename-own-file-appeared)). From here on, the data of Rusterm counts |
| 12 | Start | rustermd starts, the new rush daemon imports the records, the tabs open with the same order and pins, and `claude --resume` runs where it is certain (section 4.6) |
| 13 | Report | "Your tabs are now in Rusterm", with what was not resumed |

Steps 4 to 11 each write their name to `move.json` (atomic, synced) **before** they begin. Step 9b writes "stop sent" before it sends.

**What step 9a does with a difference.** The window is looked for first, and again directly before each restore. 0.6.2 that is opened between 8 and 9a attaches to the running tabs and keeps writing `workspaces.json`. If the old file got its name back then, the next write would replace it.

| Found | Old file | Then |
|---|---|---|
| An old window process, or a process that may be one | **Stays set aside** until the process is gone, then it is restored (4.3) | First screen, "Hangar is still open…", the button off |
| No window; another hangard, or none | Restored at once | First screen, counted again |
| No window; other sessions: one more, one less, one that ended | Restored at once | The dialog again, "Something changed since the last check. Nothing was stopped." |
| No window; another id, or one that is no longer certain | Restored at once | The same dialog |
| No window; no answer, or the process table cannot be read | Restored only if the process table can be read; otherwise it stays set aside, because a window cannot be ruled out | "Your tabs were not moved" |

If Rusterm ends while it waits for the window, its next start waits again: "after 8" in 4.3.

**The end of the old programs.** Measured on 2026-12-20 with the real 0.6.2 and the hangard of 0.3.0, in a separate environment, for `Shutdown` and for `SIGTERM`:

| What | Result |
|---|---|
| hangard itself | Gone after 17 to 45 ms, with its socket |
| Usual programs of a tab and usual foreground jobs | Gone after 2 to 42 ms |
| A tab program or a foreground job that ignores `SIGHUP` | **Still lives after 10 s** |
| A background job with its own process group, a process without a terminal | Still lives after 10 s |

The reason is in the code of both: two threads call `shutdown`. The first takes the sessions, signals them and waits. The second finds none, returns, and the program ends (`src/daemon.rs` of 0.6.2, `shutdown` and `accept_loop`). The `SIGKILL` that should follow after 500 ms is never sent. `main` has the same mistake (#164). So neither the end of the socket nor the end of hangard says that a tab has ended.

*The list.* For each process: id, start time, user, tab, and its kind. The start time is written twice: to the microsecond for Rusterm, and in the form of `ps` for a person (4.7).

| Kind | Which | Needed because |
|---|---|---|
| hangard | The process that answers on the socket | |
| Tab program | `pid` of each session in `status` | |
| Foreground job | Every member of the foreground process group of the tab's terminal, in the same session as the tab program. Rusterm does not hold the terminal; the system gives the group with the process data of the tab program (`e_tpgid`) | The tab program is mostly a shell, and the user starts `claude` in it. `claude` and the helpers that it starts are in this group |

Not in the list, and never signalled: jobs in the background of a shell, processes without a terminal, the service of Claude Code and its conversations. A process that would be in the list is left out if it is such a service or job: by its session file (`kind` is `bg`), by its arguments (`daemon`, `bg-pty-host`, `bg-spare`), or because one of its parents below the tab program is one. If its arguments or parents cannot be read, it is in the list as **wait only**. So is a process of another user, for example below `sudo`.

*Waiting.* Up to 30 s for all of them. Mostly this takes well below 0.1 s. `claude` may need time to save, so it gets the whole time.

*Ending what is left.* After the 30 s, Rusterm does what the old hangard should have done: `SIGKILL`, then up to 5 s more. The user confirmed this ("All 9 tabs stop now. Unsaved work in running programs is lost."). All of these must be true, and they are read again directly before **each** signal:

1. The process is in the list, and not as wait only.
2. The same id, the same start time to the microsecond, and the same user as Rusterm.
3. The stop was **accepted**: "stop accepted" is noted, or the recorded hangard is gone. If hangard lives and never answered, its tabs may still be working, and nothing is signalled.

The signal goes to one process, never to a group, because a group can have members that are not in the list. First foreground jobs and tab programs, then hangard, if it still lives. Between the look and the signal a very short moment remains in which an id could be used again. That is why the look is repeated for each signal.

If a process of the list still lives after that, [Rename-still-stopping](https://claude.ai/artifact/1hWafRMdBVZFFcFcoskNNy#artboard-Rename-still-stopping) appears.

*What can still slip through:* a `claude` that the user put into the background of its shell, one that started after the list was made, or a child with its own process group. This includes a helper in its own group that a listed program starts while it ends. None of them is signalled. The guard of 4.6 is the last protection: if one holds the conversation, the answer is "held", it is not resumed, and the id is kept.

Between 9a and the moment when hangard takes the request, a few milliseconds remain. The window is closed, so nobody can type `/clear` in a tab; a conversation could change only by itself, and a program that starts then is not in the list. The guard of 4.6 checks again before each resume.

**The lock.** `move.lock` in Rusterm's data folder is a `flock` on an open file (`File::try_lock`), as `restart.lock` is today. It ends with the process, also after a crash, so it can never stay behind. The file is opened with close-on-exec: neither rustermd nor a program in a tab inherits it. Rusterm releases it before it starts itself again with `open -n` (4.4). Each start of Rusterm tries the lock first. It writes its process id into the file. `incoming/` is deleted only by the holder. **A second Rusterm** that does not get the lock brings the window of the first one to the front, by that process id, and ends. It shows no window of its own. After step 13 the lock is released and a start works as today.

**Finding the old processes.** The socket alone is not enough: a second Hangar window runs without a control socket (`src/control.rs` of 0.6.2: "already active"; `src/lib.rs` only prints it), and a socket file can be deleted while hangard runs. So Rusterm also reads the process table, for processes of the same user whose program file is named `hangar`, in a `Hangar.app` **or anywhere else**: a build from the source uses the same data folder. (`hangar-preview` counts for the Preview channel.) The same program is used for other things, so the first argument decides:

| Arguments | What it is | Effect |
|---|---|---|
| `daemon serve …` | hangard | If its socket does not answer or is gone: "Rusterm cannot reach hangard". Never "No tabs are running" |
| a command of 0.6.2: `daemon` (other than `serve`), `help`, `--help`, `-h`, `version`, `--version`, `-V`, `tty`, `mcp`, `config`, `msg`, `ws`, `workspace`, `tab` | A command in a tab | Ends with its tab |
| anything else, or none, for example `--restart …`, `--list` or `-psn_0_1` | A window: up to 0.6.2 every unknown argument opens one | Must end first |
| cannot be read | Unknown | Counts as a window |

**hangard that never answers.** The screen offers only "Close window" and "Try again". By hand: `kill -TERM <pid>` after `ps -p <pid> -o lstart=,args=` has shown that it is `hangar daemon serve`. That stops its tabs as `Shutdown` does (0.3.0 and 0.6.2 handle the signal), with the same gap: a program that ignores `SIGHUP` lives on. So make the list first, as in 4.7, and look at it again afterwards. Rusterm never does this itself.

**Matching tabs with sessions.** A hangard of version 0.3.0 keeps no `tab_id` and no `snapshot`, only the folder and the live session of each place (`DaemonTabLayout`). It can still be the running one after the app was updated to 0.6.2, so this is a **main path**. The window is closed, so file and layout are both its last state. In this order:

1. By `tab_id`, where the daemon has one.
2. By place: same workspace name, same number of tabs, and at **every** position the folder in the **layout** equals the folder in the **file**. Both were written by the window. Today's `places()` compares the folder of the live shell instead, which differs after a `cd`; the move needs its own rule.
3. By folder, in a workspace with the same name, when rule 2 does not hold: the **number of tabs is different**, or a position has another folder. Positions do not count then. A tab matches only if its folder appears exactly once in the file and exactly once in the layout of this workspace. Example: the file has folders a, b, b, c and the layout has a, b, c, d. Then a and c match. Both b of the file stay without a session, and the sessions of b and d become new tabs.
4. Anything else: no match. `SessionInfo.workspace` is the name at the start of the session. It only says where an unmatched session is added, and is never a reason for a match.

**The layout can be older than the file.** The window ignores an error when it sends the layout (`src/sessions.rs:407` of 0.6.2). If two tabs with the same folder were swapped since then, rule 2 cannot see it, and their names and pins can be swapped. No conversation is lost: the id that the check finds in a session replaces the id of the file, and an id that was replaced and runs nowhere else is kept as a waiting id.

**What the search also does** (accepted in review):

- A later `workspaces.json` of the old version is recognised only when a set-aside file stands beside it.
- Workspaces pair only when the pair is unique on both sides and of the same profile.
- Two different tab ids forbid a match by place or by folder.
- A second `hangar daemon serve` counts as "cannot reach".
- A late answer is asked again for a limited time before Rusterm says that the old program cannot be reached. A late or missing answer is never "no tabs" and never "ended".
- With a hangard of 0.3.0 and a layout that is older than the file, a tab and a session in the same folder can be swapped: names and pins change places. No conversation is lost.

| Not matched | What happens | In the dialog |
|---|---|---|
| A tab of the file | It stays, with name, pin, place and settings. Its id goes to the waiting id of 4.6 and is checked there | Listed under "may not be resumed automatically" |
| A live session | A new tab at the end of its workspace, with its folder and the id that the check finds in it. The existing check adds no tabs; this is new code | Counted, and listed if it has Claude without a certain id |

The two can be the same tab twice. An extra shell is harmless, a lost tab is not. A conversation found in a live session is kept only there ("one conversation, one tab").

**Other starting points**

- **No old tab runs:** steps 5, 6 and 9b have nothing to do, and the first screen has other texts.
- **The old window runs its tabs itself**, because it got no hangard: closing it ends the tabs, and the screen says so. Then it is the case above.
- **The old socket is not the user's:** nothing is copied, started or stopped.
- **The old file is damaged or has an unknown version:** it is not changed. The user can start with an empty Rusterm; the old tabs go on.
- **The old file is missing or damaged, and hangard runs tabs:** by hand, open Hangar 0.6.2 once, then quit it and choose “僅關閉視窗（保留 Sessions）”. The other choice, “全部停止並離開”, stops all tabs. It sets a damaged file aside itself, attaches to the tabs and writes a new file, without pins and tab settings. Then Rusterm is opened again. Rusterm does not build a file from hangard alone.
- **Rusterm has its own `workspaces.json`:** normal start. It does not ask, and it does not merge. This is also so after "Start without them". Section 4.10 says how to move later.

**Why the old file is set aside.** 0.6.2 is released and cannot be changed. From its code (`src/lib.rs`, `src/store.rs`, read, not run):

| Hangar 0.6.2 is opened | Old file in its place | Old file set aside |
|---|---|---|
| Old hangard runs with tabs | Attaches to the running tabs | Attaches to them through the layout that hangard keeps. Types no `--resume`, because the ids were only in the file. Pins and tab settings are missing, and it **writes a new, incomplete `workspaces.json`** |
| No hangard runs | Starts one and types `claude --resume` in **each** tab with a saved id: every conversation would be open in both apps | One empty tab, and it writes a new default `workspaces.json` |

It reads only the name `workspaces.json`. It never looks for a backup (`.v1.bak`, `.damaged-…`, `.moved-to-rusterm`), so it cannot find the ids in one.

### 4.3 When something is interrupted

Loss of power, a crash or a forced quit of Rusterm. A loss of power ends all tabs in every case.

| Interrupted | On disk | Next start of Rusterm | Next start of Hangar 0.6.2 |
|---|---|---|---|
| Steps 1 to 3 | Old data complete, nothing new | First screen | As before |
| Steps 4 to 7 | Old data complete; `incoming/` may be incomplete | Takes the lock, deletes `incoming/`, first screen | As before. Tabs still run |
| After 8, "stop sent" not written | Old file under the other name; `incoming/` and `original/` complete | A window lives: waits for its end, first screen. Then, if hangard runs: **restores** the old file (below), first screen. Hangard is gone, for example after a loss of power: goes on with step 10 | Hangard runs: attaches to the tabs without pins and writes a new file. Gone: one empty tab and a new file. No conversation is resumed in either case |
| "Stop sent" written | The same; `move.json` has the list | Compares **only the processes of the list**. None lives: goes on with step 10; a hangard that runs now is a new one, and step 11 handles it. The recorded hangard lives, answers, and has **all** recorded sessions: the request did not arrive, so it restores the old file, first screen. The recorded hangard is gone, or "stop accepted" is noted: waits again up to 30 s and ends what is left, as in 9b. Otherwise: "The move did not finish", and nothing is signalled | One empty tab and a new file. Programs of old tabs can still live without a terminal |
| Steps 10 and 11, before the rename | The same, no hangard | Goes on with step 10 | One empty tab and a new file |
| Step 11, the rename | Atomic: the line above or the line below. `move.json` may still say "step 11" | No `incoming/workspaces.json`, and `workspaces.json` is there: the rename **was done**. Goes on with step 12. Both are there: [Rename-own-file-appeared](https://claude.ai/artifact/1hWafRMdBVZFFcFcoskNNy#artboard-Rename-own-file-appeared). Only `incoming/workspaces.json`: the line above | One empty tab and a new file |
| Step 12 | New data complete | Normal start: attaches to rustermd, or opens the saved tabs | One empty tab and a new file |
| rustermd does not start | New data complete, old file under the other name | "The move did not finish" | After "Open Hangar": its old tabs, opened again |

**A known limit.** Once the bytes of `Shutdown` are out, nothing is restored and nothing is signalled until the recorded hangard is gone. If the request was lost in a way that nobody sees, the screen "still stopping" stays until the Mac restarts.

"Goes on" needs no new confirmation: the user confirmed the stop, and the tabs are gone. Rusterm decides by what it finds (files, sockets, processes) and uses `move.json` only to know where to look.

**A process of the list lives on after the 30 s and the `SIGKILL`.** This is rare: it is wait only, the system cannot end it at the moment, or hangard never answered. The stop cannot be taken back. The screen [Rename-still-stopping](https://claude.ai/artifact/1hWafRMdBVZFFcFcoskNNy#artboard-Rename-still-stopping) says so and offers "Check again" and "Close window". It is the same when hangard is gone and the program of a tab still lives. Nothing is restored, rustermd is not started, and there is no "Open Hangar" until all recorded processes are gone: an old app that is opened now would find no sessions and no file, or with a restored file would resume everything. After that, "Check again" or the next start goes on with step 10. A restart of the Mac ends them in any case.

If the request was **refused or could not be sent** (no connection, another owner), nothing was stopped: the old file gets its name back, and "Your tabs were not moved" shows the reason.

**Restoring the old file**, the same code for every case:

1. No Hangar window process may live; it would write over the restored file. If one lives, Rusterm waits and restores nothing.
2. If a `workspaces.json` is in the way, it was written by 0.6.2 in the meantime. It gets the name `workspaces.json.hangar-<time>`. It is never overwritten and never deleted, and it does not stop the restore. What it adds is merged in (below).
3. The set-aside file, by the name and the checksum in `move.json`, gets the name `workspaces.json`. If it is missing or its checksum is wrong, the copy in `original/` that `move.json` names is written to a new file, synced and renamed instead. If step 2 found a file that adds something, the merged file is written to a new file, synced and renamed, and the set-aside file stays under its name. The folder is synced.

An interruption between 2 and 3 leaves no `workspaces.json`, and the next start does 3.

**If the user opens Hangar after step 9a:** it has one empty tab and starts a new hangard. Rusterm looks again right before the rename of step 11. If it finds a window or a hangard, it does not commit, and the screen [Rename-hangar-opened](https://claude.ai/artifact/1hWafRMdBVZFFcFcoskNNy#artboard-Rename-hangar-opened) asks the user to quit Hangar. The text depends on the tabs, as the quit dialog of 0.6.2 does:

- **The new hangard runs tabs:** "Quit it and choose “僅關閉視窗（保留 Sessions）”, then try again." and "Rusterm asks again before it stops the tabs that run there now." The user may have started work there.
- **No tab runs:** 0.6.2 closes without a question, so the text is only "Quit it, then try again."

"Try again" counts the tabs of the new hangard. None: it goes on. Some: the confirmation comes again for them, with the steps 5, 6, 9a and 9b and a new list of processes, and they become new tabs at the end. Cancel stops nothing, and the screen stays. If the user chose “全部停止並離開”, the tabs are gone and it goes on.

### 4.3.1 The state machine

`move.json` in Rusterm's folder holds the state. It is written in one synced step, always **before** the action that it names begins. Every action is safe to repeat.

| `step` | Action | Next | What can end it early |
|---|---|---|---|
| `idle` | Nothing is under way. Going back here writes a new `move.json`, with no marks of the move that ended | `copy_file` | |
| `copy_file` | Step 4: delete `incoming/`, copy the old file, convert the copy to version 2, match its tabs, add a tab for each unmatched session | `check` | The old file cannot be read; hangard does not answer: `idle` |
| `check` | Step 5: the Claude ids of the running tabs go to the copy; every id is also a waiting id. Tabs that could not be checked go to the dialog with the approved lines | `confirm` | Only a copy that cannot be written or read back, or a hangard that does not answer: `idle` |
| `confirm` | Step 6: waits for the user | `copy_profiles` | Cancel: `idle` |
| `copy_profiles` | Step 7: copy the `claude` folders of the profiles that the file names, compare | `set_aside` | No space, a read error, a copy that differs: `idle` |
| `set_aside` | Step 8: look for a window; copy to `original/`; **then** write the name and checksum of both files to `move.json`; **only then** rename the old file; look for a window again and compare the renamed file | `last_check` | A window before the rename, or another checksum after it: the old name is given back, `idle`, first screen. The rename worked and a later action failed: `restore`. A window that appears after the rename is found by `last_check` |
| `last_check` | Step 9a | `stop_send` | A difference: `restore` (the table of 4.2). Rusterm's file exists: `restore`, "found workspaces" |
| `stop_send` | Step 9b: the list and "stop sent" in one write, then `Shutdown`. As soon as the bytes are out `stop_unanswered` is noted; the answer replaces it with "stop accepted" | `stop_wait` | No list, a failed write, a request of which no byte went out, or a refusal: `restore`. A late, broken or missing answer is neither: `stop_wait` |
| `stop_wait` | Wait 30 s for the list, end what is left, wait 5 s | `stop_rush` | A process still lives: stays, screen "still stopping" |
| `stop_rush` | Step 10. The result of `old_rush::stop_old_rush` (whether it stopped, why it did not, and the folder to import from) is written to `move.json` as `rush_left`, `rush_source` and `rush_done`, in one synced step, before step 11. `rush_left` and `rush_source` stay there after `done`, also through a new move, until the result of the import is noted (`Mover::pending_import`, `Mover::note_import`). Its failure is noted and does not stop the move | `commit` | |
| `commit` | Step 11: look; a file at the old place is merged into `incoming/` (below); copy changed profile files again; look again; compare the checksum of `incoming/workspaces.json`; rename it | `done` | An old window or hangard: stays, "Hangar was opened". Rusterm's file exists: stays, "found workspaces". Neither file, or another checksum: "The move did not finish" |
| `restore` | Give the old file its name back (the rules below) | `idle` | A window lives: waits. A file cannot be read or written: the failure screen with the reason. The file is back but `idle` cannot be written: "Your tabs were not moved" with the reason |
| `done` | Steps 12 and 13 are the window's. `after` says what is still due (5.0) | | |
| `move_back` | Note the step before. Rename Rusterm's file to `….returned-to-hangar`, `incoming/workspaces.json` to `….incoming-returned-to-hangar` and `incoming/next.json` to `….next-returned-to-hangar`, as far as they exist, then `restore` | `idle` | A rename fails: back to the step before |
| `move_in` | Rename Rusterm's file to `….before-move-<time>`. `original` stays until a new move replaces it | `idle` | |

With no old tabs, `check` has nothing to ask. A hangard without tabs is still stopped in `stop_send`.

**One rule for the whole machine:** from the moment the old file is set aside until it is restored or the commit is done, `incoming/` is never deleted, `copy_file` never runs and the first screen never appears. The same holds while something of a move is left and nothing says why: no `move.json`, no `workspaces.json` of Rusterm, and `incoming/`, `original/` or a set-aside file without an old file beside it. (After `done` or `idle`, a file of Rusterm that was deleted by hand is an ordinary start.) Every entry (start, check, confirm, cancel, `move-in`) asks this one question. Cancel outside `confirm` does nothing but show where the move is: "Your tabs were not moved" while nothing was stopped and no stop was sent (not in a second round), "still stopping" while a process of the list lives, the quit-Hangar screen while a window or a hangard runs, and otherwise "The move did not finish" (the tabs were stopped; the next start goes on).

**A newer file or list never loses without a word, and a restore never blocks.** When a restore or a commit finds a file at the old place that is not the one it expects, both originals stay under their own names (the set-aside bytes, and `….hangar-<time>`), and the file that takes the active place is a **merge that only adds**: the base (the set-aside file for a restore, `incoming/` for a commit) plus what the other file has and the base lacks.

- Desks (profiles) are paired by `profile.id`, not by place; a desk that only the other file has is added with its profile. Tabs are matched by conversation id first, then by `tab_id`, and then by workspace name, place and folder **only when neither tab has a conversation id**; otherwise the tab is added. A duplicate is better than a pin or a name on the wrong tab. A tab of the other file whose ids all sit in a matched tab hands its pin and its name to that tab when the tab lacks them, and is added when the tab has another name. A tab that exists only in the other file is added. A tab that is in another workspace there is moved into it. A blank tab that exists only there says nothing and is not added.
- A conversation id that the other file has and the tab lacks becomes the id of the tab; the id that it replaces stays as a tab of its own with the waiting id. A pin that either file sets is set, so a pin that was removed in Hangar can come back. A name that the base lacks is taken; when both have one, that of the newer file.
- Workspaces: name, pin and folder, and the tabs that moved into them. A workspace that only the other file has is added. The order of tabs, and of workspaces, is that of the newer file only when every tab (every workspace) of the base has a match there. A workspace that was renamed there comes back under both names, the old one with a blank tab. The selection of a workspace is kept inside its tabs after tabs moved out. Tab settings (`features`) are taken when the base has none.
- Nothing is removed. The result passes `Saved::valid()` before it is written. If it does not: the base stays as it is, the file at the old place keeps a name of its own (`….hangar-<time>`; at a commit it stays where it is), and the move goes on. No file is lost and nothing blocks. The name of that file is given to the user: in the output of `move-back`, in the report of the last screen (`unmerged`; the name stays in `move.json`, and a report names it while the file is there) and, after a restore before the stop, behind the reason of "Your tabs were not moved". The sentence, approved by the user on 2026-12-21: "Hangar's tab file could not be merged. It is kept as <path>." A restore that is followed by the first screen says nothing there; the report of the next move names the file.
- **The file that is put back for Hangar 0.6.2 is written in its format.** 0.6.2 reads version 1 only and leaves a file of a higher version alone (`load` in its `store.rs`). So a merged file is written as version 1 with the fields that 0.6.2 reads: `selected`, `workspaces` (name, folder, selected, pinned, sort, features, tabs with `tab_id`, folder, pinned, `claude_session_id`, names, status, summary, features), `font_size`, `workspace_sort`, `features`, `inspector_open`. A conversation that waits (`waiting_claude_session_id`) is written as the `claude_session_id` of its tab, as 0.6.2 itself had it. Inactive desks, `profile` and `auth_source` exist only in the file of Rusterm, which keeps them, and in the original files, which are kept. The file of Rusterm stays version 2.
- At a commit nothing is stopped for this, so there is no dialog: the merged file is committed. With tabs to stop (the second round) the approved dialog shows the right count.

A restore blocks only when a file cannot be read or written. A readable file at the old place, and no set-aside file: the restore was done and the file stays.

**The second round** ("Try again" of 4.3, when the new hangard runs tabs) is marked with `"again": true`. It goes `check`, `confirm`, `last_check`, `stop_send`, `stop_wait`, `stop_rush`, `commit`; step 8 is not repeated and the file that 0.6.2 wrote stays where it is. Its tabs are added in `incoming/next.json`, whose checksum is noted. It takes the place of `incoming/workspaces.json` when its hangard is gone, not before. A session whose `tab_id` is in the file already is that tab, not a new one. Cancel, a difference or an interruption before the stop goes back to `commit`, which looks again; Cancel only works out the screen, it never goes on by itself; if the hangard of the round is gone by then, the complete `next.json` is taken over first. A new hangard without tabs is told to stop, after one more look for a tab and a window.

**The next start after an interruption**, by the step that is in `move.json`. A `move.json` that cannot be read, is damaged or has a newer format: "The move did not finish", and nothing is deleted, restored or signalled. No `move.json` and no `workspaces.json` of Rusterm, but `incoming/`, `original/` or a set-aside file without an old file beside it: the same screen.

| Interrupted in | Rusterm finds | It does |
|---|---|---|
| `copy_file`, `check`, `confirm`, `copy_profiles` | First round | Deletes `incoming/`, first screen |
| `check`, `confirm`, `last_check` | Second round | `commit` |
| `set_aside`, `last_check` | The old file was not renamed yet | Deletes `incoming/`, first screen |
| the same | A window | Waits for its end |
| the same | hangard runs | `restore`, first screen |
| the same | No hangard | `stop_rush`; `commit` compares a file at the old place |
| `stop_send` | No list in `move.json` | As `last_check` |
| `stop_send`, `stop_wait` | `stop_unanswered` is noted and the recorded hangard lives | It may still be stopping: `stop_wait`. Nothing is restored and nothing signalled |
| the same | The recorded hangard lives and neither mark is noted: it answers and has all recorded sessions | The request did not arrive: `restore` (second round: `commit`) |
| the same | The same, but it does not answer or lacks a session | "The move did not finish". Nothing is signalled |
| the same | The recorded hangard is gone, or "stop accepted" is noted | `stop_wait` again. It goes on only when no process of the list lives **and** hangard is gone |
| `stop_rush` | `rush_done` is not set | `stop_rush` again |
| `stop_rush`, then `commit` | `rush_done` is set | The stop is not done again: `OldRush::restore(stopped, source)` from `move.json`; `commit` |
| `commit` | `incoming/workspaces.json` only | `commit` again |
| `commit` | `workspaces.json` only | It was done: `done` |
| `commit` | Both | "Rusterm found workspaces that were not there before" |
| `commit` | Neither | "The move did not finish" |
| `restore` | | `restore` again |
| `move_back` | Rusterm's file is still there | Nothing was done: the step before |
| `move_back` | It was renamed, or there was none | Renames what is left, `restore` |
| `move_in` | Rusterm's file is still there | Nothing was done: normal start |
| `move_in` | It was renamed | First screen |

"Goes on" needs no new confirmation.

While a move is under way, `move-in` refuses. `move-back` refuses while a process of the list lives.

**`move.json`** (format 1):

```json
{
  "format": 1,
  "step": "stop_wait",
  "source_sha256": "…",
  "original": { "copy": "…/original/workspaces-<ms>.json", "set_aside": "…/workspaces.json.moved-to-rusterm", "sha256": "…" },
  "hangard": { "pid": 500, "started_us": 1 },
  "sessions": [{ "id": 1, "claude": "…" }],
  "unsure": ["name"],
  "stop_accepted": true,
  "processes": [{ "pid": 501, "uid": 501, "started_us": 1, "started": "Sat Dec 20 10:00:00 2026", "kind": "tab_program", "session": 1, "tab": "name", "wait_only": false }],
  "ended_ms": 1766224800000
}
```

`processes` is there from the moment "stop sent" is written: that is its mark. A field that has no value yet is left out. `ended_ms` is the time at which all of the list were first seen gone; after a crash that is later than their end. `incoming_sha256` is noted at each write of `incoming/workspaces.json`. `move.json`, `incoming/` and `original/` have mode 0600 and 0700. No arguments of processes are written.

**A profile folder that is already there** (a second move) keeps what it has. Of a transcript, the longer file wins when the shorter one is its beginning; two that went on apart both stay, and the guard answers "unknown". Any other file that differs is replaced, and the one that was there gets the name `<name>.before-move` or the next free number; a file that this move copied itself and nobody changed since is replaced without one.

**A file that cannot be read for a moment.** One session file that is read while `claude` writes it makes every conversation "unknown" in that look. So while an answer is "unknown", the move asks the guard again for about 1 s: one round for all tabs together, off the thread that draws. A new answer can only turn "unknown" into "held" or "free", and "free" still follows the rules of 4.6. What is still unknown then keeps its id and is not resumed.

**Stop points for the trial.** A build with the Cargo feature `trial-stops` reads `RUSTERM_TRIAL_STOP=<step>:before` or `<step>:after` and ends there at once, without cleaning up; with `:hold` added it waits there to be killed. `<step>` is a value of `step`, except `idle` and `done`. `after` means that the action is done and the next step is not written.

### 4.4 Where Rusterm was opened

- **Finder, Spotlight, Dock:** the parent is launchd. Nothing special.
- **An old tab, with `open`:** the same parent, but the variables of the tab are inherited (`man open`). Rusterm removes them.
- **An old tab, as a direct command:** Rusterm is a child of the old hangard and would end with the tab. It finds the old hangard among its parents, starts itself again with `open -n`, and ends.

### 4.5 The old rush daemon

It does not end with hangard. Rusterm stops it in step 10, after hangard is gone and before the commit:

1. The old hangard is gone, so it cannot start the daemon again. All old tabs are gone, because a write in progress is not waited for.
2. No other program uses it: `status` shows no running command, and no process outside the old tabs has the old runtime folder as `RUSH_DAEMON_DIR`. A request of the daemon on its way (`http_pending`) counts like a running command. A field of `status` that is missing counts as running. Protocol 1 has neither `active_commands` nor `http_pending` (checked against a real one), so the check of the programs is all there is for a request on its way. That check is not enough: in protocol 1 a request of `gh`, `glab` or `gcloud` runs in a pool of threads of the daemon and is invisible in `status`, `SIGTERM` cuts it, and the client then runs the real program, so a write can happen twice (two comments on GitHub). So for protocol 1 only: if a process of this user is a service of Claude Code (`claude daemon`, `bg-pty-host`, `bg-spare`) or has the session file of a background job, nothing is signalled and the reason is `a background conversation of Claude may still use it: process <pid> (<name>)`. Rusterm does not wait for a quiet moment, since a request lives for milliseconds. The daemon then stays, the new daemon starts with an empty state and says `locked`, and the records of the old one are not brought over later: after a start with an empty state nothing is imported (section 1.3). To keep the records, the background conversations must end before the move. A daemon of protocol 2 refuses new requests once it is prepared, so it does not need this. Only processes of this user are looked at, not the daemon itself and what it started.
   - "Cannot be read" means that the read fails for a process that **still lives** (it is tried for a second, because a process that changes its program or ends fails for a moment), or that the list of processes cannot be read. Then the daemon counts as used.
   - macOS **hides the environment of its own programs** (`/bin/zsh`, `/bin/sleep` and others), without an error. Measured on 2026-12-20: about 600 of 1000 processes of the user. Were that "cannot be read", the daemon would never be stopped and nothing would ever be imported. A hidden environment therefore says nothing, and the processes are counted. The count is in the reason when the daemon stays, and in the log in every case.
   - A process with a hidden environment still counts when its arguments hold the old folder. One that hangs below a program with the old folder is covered, because that program counts.
   - Of an environment only `RUSH_DAEMON_DIR` is kept. Nothing else is recorded or printed, because it can hold secrets.
   - What can slip through: a system program without a readable parent that only has the folder in its environment. Its later commands run without the daemon: they work, without telemetry and without the limit.
3. Rusterm connects to the old `rpc.sock` and reads the process id of the other side (`LOCAL_PEERPID`). It must be equal to `daemon_pid` in `status` and to `daemon.pid`, and the process must belong to the same user.
4. Protocol 2 (`build.protocol_version` in `status`; the version number is not looked at, and 0.3.2 has it too): `prepare_upgrade` and `shutdown_for_upgrade` with the process id. They need 10 s without work, so an answer `busy` is asked again for up to 15 s. A daemon that was prepared and does not stop is released with `cancel_upgrade`. If they still fail, or fail for another reason, `status` is asked once more, and with no running command: `SIGTERM`. Protocol 1, which has no `build`, is the usual case on the Macs that are moved: always `SIGTERM`. Never `SIGKILL`. The program file is not compared.
5. Rusterm waits until the process is gone and `daemon.lock` is free. Then the new daemon starts and imports.

**The order.** Every old runtime folder is handled in step 10: `~/Library/Application Support/hangar/rush`, `~/.hangar/rush` and `/tmp/hangar-rush-<uid>`. Which of them the old daemon really used can only be seen while it runs, so the stop returns that folder together with its result, and the new daemon is started with this value. The folder of a daemon that ran and was stopped wins, then that of one that stayed (the new daemon says `locked`, and nothing of it is imported), then the one written last. After an interruption before the result is saved, step 10 runs again; the daemon that was stopped wrote its folder last. After it is saved, step 10 is not run again: the result is made from `move.json` with `OldRush::restore`. The second round stops the daemon again, because the Hangar that was opened may have started one. The result of the move (`Report`) carries it as `Report::old_rush()`; whoever starts the new daemon gives it to `old_rush::start_importing`, and nothing starts that daemon before.

If one of these does not match, **no signal is sent**. The old daemon stays, the new one starts with an empty state, and the last screen says it. rush measured step 4 for protocol 1 in a temporary folder: it ended in about 0.1 s and the counters were saved.

`/tmp/hangar-rush-<uid>` is not removed by the move. After a restart of the Mac it is gone.

### 4.6 Conversations in the background

Claude Code can move a conversation to the background. A supervisor process runs it, and it keeps working after its terminal is closed. When the supervisor itself is ended from outside, the conversations stop unless a new supervisor connects within about a minute ([the supervisor process](https://code.claude.com/docs/en/agent-view#the-supervisor-process)).

The service and its jobs lead their own process groups. hangard signals only the groups of the terminal, so **they live on when hangard stops**, and Rusterm does not signal them either (4.2). This was checked with Claude Code 2.1.353 and is written down in `src/claude_session.rs` (head of the file). Another version may behave differently, so an end at any later time must work as well.

**The guard.** Comparing ids is not enough. When a conversation goes to the background it gets a **new** session id; the transcript of the old one ends with a `continued-in` record. 0.6.2 knows nothing of this, so its file often holds the old id X while the job Y goes on. `claude --resume X` would then start a second copy.

The guard is therefore a new question to the code that follows conversations today (`Folder`, `Transcripts::moves`, `resumed_from`, `attached_to` in `src/claude_session.rs`), not a second implementation. For a saved id X:

1. `chain(X)`: X and every session after it, by `moves()`, in **each** folder of the list below, then joined. A conversation can begin in the old profile folder and go on in the new one. Two folders that give two different ends: unknown. The guard calls `moves()` with `parked = true`. Then a transcript whose last part says nothing (`Tail::Beyond`) gives no answer; with `false` the code would take X itself as the end.
2. For each living session file of each folder (a file of an earlier process with the same id says nothing: its `procStart` differs, or, without one, its `startedAt` or, also for a file that cannot be read, the time it was written is before the process **and before the start of the Mac**: process ids begin anew then. Claude Code 2.1.353 always writes `procStart`, so the second rule is only a safeguard, and a file that is a few seconds off counts as one of a living process): its id, its own chain, and the id that its process was started with (`--resume`).
   The files are read before the process table, so a process that wrote one of them is in the table. But the id of a killed `claude` can go to a new process between the two. So each process of the table that has a session file is asked for its start again, once, after the table was read (one with a file that cannot be read is not asked: the answer is unknown then, as before):
   - The start fits the file: the file counts.
   - It does not fit: the file is as good as absent in this look. It holds nothing, and it does not hide what the process that has the id now was started with.
   - It is not known: the file counts, and the arguments of the process count too. If they open a conversation that cannot be told, the answer is unknown.
   - A living process whose file does not count for certain and whose arguments cannot be read counts as one that shows a conversation that cannot be told. One that, asked then, says neither its start nor its folder has ended and leaves no doubt.
3. The answer:

| Answer | When | What happens |
|---|---|---|
| **Held** | A living process is in the chain of X, or X is in its chain, or a job was started from a member of the chain, or a terminal is attached to such a job | Not resumed, id kept |
| **Unknown** | The chain cannot be followed (`moves()` gives nothing, a broken record, more than 8 moves), a session file or folder cannot be read, the process table is empty, **a living `claude` in the same project shows a conversation that cannot be told (`Detection::Unsure`)** (below), or somebody still writes a transcript of the chain (below) | Not resumed, id kept |
| **Free** | Everything was read, and nothing of the above | The **end** of the chain is resumed, not X. The saved id and the waiting id of the tab become that end before the command is typed, so the next start does not begin at X again |

A `claude` without a session file that was started with `--resume <id>` is known by that id: it holds that conversation and what came of it, and it is not "cannot be told" for any other. A name or a search word in place of the id says nothing, so it counts.

**The same project** means: the working folder of the living process (`folder::of_process`), written by the rule of `encode_project_dir`, is the name of the project folder in which a transcript of the chain lies. If the working folder cannot be read, it counts as the same project. Tests: `an_unsure_claude_in_another_project_does_not_matter`, `an_unsure_claude_without_a_folder_counts`.

**Somebody still writes.** A recent write is not "unknown" by itself: at a normal restart, and in the move, `claude` has just saved every conversation before it ended, and all of them would stay closed. The question is whether somebody **still** writes:

1. The process table, the session files, the chain and the `Unsure` rule decide first. "Held" or "unknown" from them is final.
2. Only when they say "free" and a transcript of the chain was written in the last 60 s, the size and time of each transcript of the chain are noted. About 2 s later they are read again, and the processes are asked again. Any change, also a shorter file, is "unknown".
3. All tabs share that one wait. It does not stop the window. A conversation that was written longer ago is resumed at once.
4. A time in the future or a file that cannot be read is "unknown".
5. Nothing is typed into a tab that was closed during the wait, in which the user has typed, or in which a `claude` already runs.

The wait and the second look run off the thread that draws, as does the whole question for a click (reopen, Resume). Only the first look of a cold start runs before the window shows.

The move knows when the recorded holders ended and passes that time to the guard: any write after it is "unknown", and nothing is watched.

The cost: a writer that is silent for more than 2 s and has no process or session file that shows it is not seen. That takes a `claude` that the process table and both file rules miss, which is a smaller risk than conversations that do not come back after every restart. No recent write proves nothing and is never used as a reason to resume.

**Which folders.** Sessions and transcripts of an old tab are in the **old** profile folder, also after the copy. The guard and step 5 get an explicit list of folders: `~/.claude`, `~/.hangar/profiles/<id>/claude` and `~/.rusterm/profiles/<id>/claude`. They do not use `Binding::config`, which names only the new place after the rename. The old folders stay in the list as long as they exist.

Processes that are ending get up to 10 s. Then:

| Answer | Tab | Last screen |
|---|---|---|
| Free | The conversation is resumed as usual | Counts as resumed. No line about the background, also when the confirmation had named it |
| Held | Plain shell in the same folder, with the same name and pin; the id is kept | "… still runs in the background. It was not opened a second time." |
| Unknown | The same | "… was not resumed, because Rusterm could not tell whether it still runs: a. Rusterm keeps its ID and checks again at the next start." |
| Held, and the process ends later | The same. Rusterm types nothing into a tab that the user may be using | Unchanged; it said what was true at that moment |

Rusterm never ends a background process. Its work belongs to the user. The same is true for any other process that is not in the list of 4.2: if a child of an old shell still has the conversation, the answer is "held".

**The guard is at every place that types `--resume`**, also after the move:

| Place | Today | With the guard |
|---|---|---|
| `resume_saved_claude_tabs` (`src/lib.rs`), at a cold start | Only "another tab has it" | Held or unknown: shell, id kept |
| `reopen_closed_tab_now` (`src/lib.rs`), also for `reopen_tab` of the command and MCP | Only `holds()` | The same. The tab opens first and the guard is asked after: the answer says `resumed_claude: false` and `claude_resume: "checking"` |
| `resume_now` (`src/start_claude.rs`), the Resume button | Only `open_elsewhere()` | Does not type |

**How the id is kept.** Today a plain shell in a tab clears its saved id within seconds (`resolved_session_update`). A conversation that was not resumed would be forgotten. So a saved tab gets one more optional field, `waiting_claude_session_id`. The move writes every saved id there, also for the tabs that it resumes. Each place that handles ids today needs a rule for it:

| Place | Rule for the waiting id | Test | The further ones (#289) | Test |
|---|---|---|---|---|
| `resolved_session_update` (`lib.rs`) | A plain shell, an exit or a failed resume does not clear it. Cleared when the conversation was **taken up**, see below | `waiting_id_survives_a_plain_shell`, `…_an_exit` | The same; see also `resume_look.rs` below | `a_report_before_the_process_is_seen_forgets_nothing` |
| `save_desk` (`lib.rs`), `SavedTab` (`store.rs`) | Saved; the file version stays 2 | `waiting_id_round_trips`, a file without it loads | Saved and loaded as `further_waiting_session_ids` | `all_three_are_there_after_a_restart` |
| `saved_tab_session` (`lib.rs`) | Read; an id that is not safe is dropped, as today | `unsafe_waiting_id_is_dropped` | Unsafe and double ids are dropped, at most 8 | `the_list_is_as_long_as_it_may_be_and_has_only_safe_ids`, `the_first_further_one_waits_when_no_other_does` |
| `attach_listed` (`lib.rs`) | Goes to the attached tab | `waiting_id_survives_a_reattach` | Goes to the attached tab | `further_ids_survive_a_reattach` |
| `attach_unlisted` (`lib.rs`) | A tab with a waiting id is not free for a match by folder | `a_waiting_tab_is_not_taken_by_folder` | A tab with one has a waiting id, by the invariant | `the_first_further_one_waits_when_no_other_does` |
| `resume_saved_claude_tabs` (`lib.rs`) | Without a `claude_session_id`, the waiting id is asked. With both, the one that was used last is resumed and the other waits on (see below). When that one is the one it waits for and it is not free (another tab has it, held or unknown), its own is resumed | one for each case | Asked after the two above, only when neither can be resumed | `a_further_one_is_resumed_when_the_first_two_cannot_be`, `…_when_the_watched_one_is_written` |
| `reopen_closed_tab_now` and the list of closed tabs (`lib.rs`) | Closing a tab keeps it in the closed entry; reopening brings it back. It ends with the entry. A reopened tab leaves an id only to a tab that **shows** that conversation, not to one that waits for it too (`shows_in_a_tab`) | `waiting_id_comes_back_with_a_reopened_tab`, `a_reopened_tab_gets_its_conversation_when_another_one_only_waits` | As the waiting id | `further_ids_come_back_with_a_reopened_tab` |
| The copy of a tab at `lib.rs` (`claude_session_id: None` for a new tab) | A new or copied tab gets none | `a_copied_tab_has_no_waiting_id` | None | `a_copied_tab_has_no_further_ids` |
| `also_holding` (`resume_once.rs`) | Counts as held. A tab that shows the conversation comes before one that waits for it | `one_conversation_one_tab_with_a_waiting_one` | Counts as waiting for it; only that id leaves a tab | `of_two_tabs_that_wait_for_one_only_the_first_keeps_it`, `no_conversation_of_the_list_is_resumed_beside_the_tab_that_has_it` |
| `leave_the_conversation` (`resume_once.rs`) | Clears both | `the_tab_that_leaves_forgets_both` | Stays: only the conversation that another tab has goes | `a_further_one_stays_when_the_tab_leaves_its_own` |
| `holds_elsewhere`, `claim_claude`, `not_resumable` (`stop_check.rs`) | The tab that shows it takes it; the other loses the waiting id. A waiting tab is not "missing" | one for each | The first moves up when the waiting id goes | `the_first_further_one_waits_when_no_other_does` |
| `see`, `take_answers` (`resume_look.rs`) | A tab whose transcripts are still being read keeps both ids; closing it takes the open question along | `a_tab_that_is_closed_meanwhile_keeps_its_ids_and_comes_back_with_them` | Asked about with the others; one that is seen is taken up, one that is an earlier part of what the tab has goes | `a_further_one_leaves_the_list_when_it_is_taken_up`, `an_earlier_part_of_what_the_tab_has_leaves_the_list` |
| `name_the_doubles`, removal of doubles, `has_id` (`claude_scan.rs`) | The same on the raw file, for both fields | `doubles_across_both_fields` | The same on the raw file, also the list | `further_ids_are_doubles_too` |
| `open_elsewhere` (`start_claude.rs`) | Counts as open elsewhere | `resume_is_not_offered_for_a_waiting_id` | Counts as open elsewhere | `a_further_one_counts_as_open_elsewhere` |
| Count of saved tabs (`daemon_upgrade.rs`) | Counts as resumable | `the_count_includes_waiting_tabs` | Covered by the invariant | `the_first_further_one_waits_when_no_other_does` |
| Output of tabs and closed tabs (`lib.rs`, `mcp.rs`, `cli.rs`) | Shown as its own field | `tab_list_shows_the_waiting_id` | Its own field | `tab_list_shows_the_further_ids` |
| Layout `snapshot` for rustermd (`lib.rs`) | Comes with `saved()`; nothing to write | `the_snapshot_has_the_waiting_id` | Comes with `saved()` | `all_three_are_there_after_a_restart` |

**For the hint in the tab** (5.1). The window keeps for each tab that was not resumed the id and the reason (`src/resume_notice.rs`). A check only asks (`Rusterm::check_again`). "Resume" asks again and then types at an empty prompt (`Rusterm::resume_again`). The reason is of this run and is not saved.

**One conversation, two presses.** Two checks can run side by side and both say "free" before a `claude` runs. So the end of the chain is reserved for one tab right before the line is typed, and for 30 s after it: by then the process shows who has it. Another tab gets "still open somewhere else". A line that was not typed gives the reservation back.

**What the guard does not see**

- A `claude` that needs long to end after its terminal is gone, was not started with `--resume`, has removed its session file and writes nothing for 2 s. [#175](https://github.com/chrischeng-c4/hangar/issues/175) closes this: no tab is opened while the old hangard is still stopping.
- A conversation that was opened inside a running `claude` with `/resume` has no record in the process arguments. It is seen only through the session file of that `claude`, which names it once Claude Code has written the change.

**Which of two was used last** (#376). The time of the last prompt or answer that the transcript records, from the end of the conversation on: its last part first, then the parts before it. Not the last write: Claude Code also writes when it ends, so of two that end together the order of their ends would decide. A `user` or `assistant` entry counts; not one of a subagent (`isSidechain`), not `isMeta`, not a summary of a compaction, not the result of a tool, not a command of Claude Code itself or the note of a turn that was cut off, not what Claude Code writes in the user's place (a task or system notification, a reminder, a message of another session, the output of a `!` command), and not a message that Claude Code made up (`<synthetic>`, an API error). The end of the file is read, at most about 5 MB and for 250 ms for each conversation, on the thread that asks the guard. Only the time is taken: nothing of the content is kept or logged. A conversation without such a time counts with the time of its last write. At the same time, or when neither is known, the tab's own one is resumed. Tests: `resume_used_tests.rs`.

**More than two** (#289). `waiting_claude_session_id` keeps its meaning. A second optional field, `further_waiting_session_ids`, holds more, the newest first, at most 8. A tab that has one in it always has a waiting id: when that one goes, the first of the list moves up. So code that only asks whether a tab has a conversation needs no change. One gets into the list when the tab's own conversation was not resumed, was not seen since, and another one is written into its place; also when a saved id would replace one that still waits. That the own one was not resumed is saved with the tab (`own_waits`), so a restart of the window does not forget it. A stop that writes what runs into the tab decides as the window does: the waiting one that runs changes places with the own one, a further one that runs is taken up, and an own one that was not resumed waits on. Of the tabs that wait for one conversation, one that has it as its waiting id comes before one that has it further behind. It leaves the list when it is taken up in this tab, or when it is an earlier part of one that the tab has. At a start the tab's own and the waiting one are asked about as above, then the further ones; one is resumed, the others go on waiting, and the notice is about the same one as before. An older version does not know the field and drops it: it loses only what it loses today.

**When a conversation was taken up.** The waiting id X of a tab is cleared when one of these is seen in that tab:

- `detect` finds a member of the chain of X; or
- `detect` finds **any** conversation in a `claude` process that was started with `--resume` of a member of the chain. This is the case of a user who resumes and types `/clear` at once: the window may never see X itself, but the process that opened X shows that it was taken up.

**A tab with two ids keeps both** ([#281](https://github.com/chrischeng-c4/rusterm/issues/281)): when the tab takes up X and has another conversation of its own, that one takes the place of X and waits. The same holds when the user changes from one to the other with `/resume` inside Claude. When it is an earlier part of what was taken up, it goes. The `--resume` of a process counts once: after a `/resume` or `/clear` it still names what the process was started with, and says nothing about the tab any more. In a profile that was not seen signed in (4.9), X is the tab's own one at once, so the file has both. When that Claude ends before the profile was seen signed in, X waits again and the other one is the tab's own again, unless another tab has got that one meanwhile. This holds for a line that the user typed and for one that Rusterm typed, and the sign-in is asked about again as long as that Claude runs. A tab whose own conversation another tab gets at a start keeps the one that it waits for. The starts after it follow the rule above: the one that was used last is resumed and the other waits. So a second conversation that was only opened, and not written, gives way to the first one at the next start, once and not back and forth. A limit: that X waits again is known in memory only. After a restart of the window, or when the whole shell ends, X is forgotten in this tab when its Claude ends before the sign-in was seen, and the other one waits on. The transcript of X stays on the disk. Another limit ([#289](https://github.com/chrischeng-c4/rusterm/issues/289)): when neither was resumed and the user starts a new `claude` in it, the new one is the tab's own, X waits on, and the one that was the tab's own waits behind X (see below). Tests: `a_tab_with_two_ids_keeps_both_when_it_takes_up_the_second`, `a_tab_with_two_ids_keeps_both_while_a_profile_was_not_seen_signed_in`, `a_restart_of_the_window_keeps_both_ids_of_a_tab_that_took_up_the_second`, `a_change_inside_claude_keeps_both_ids`, `of_two_ids_none_is_lost_when_the_line_was_not_typed`, `of_two_ids_none_is_lost_when_the_resumed_one_ends_before_the_sign_in`, `an_id_that_comes_back_is_not_taken_from_another_tab`, `a_tab_that_loses_its_own_conversation_keeps_the_one_it_waits_for`, `a_stop_changes_none_of_two_ids`, `of_two_ids_the_starts_after_a_change_agree`.

Whether one is in the chain of the other is read from the transcripts on a thread ([#298](https://github.com/chrischeng-c4/rusterm/issues/298)). The rules above are applied when the answer is there, to what was seen in the tab in the order in which it was seen; until then the tab keeps its ids, its name and its notice. What holds when the answer does not come is in [window-and-rustermd.md](window-and-rustermd.md#the-conversation-of-a-tab-298). A tab with two ids whose shell ends before the answer, because the user stops all tabs, can forget its own one ([restart-window.md](restart-window.md#when-the-disk-does-not-answer-before-a-stop-298)).

It is not cleared while the profile is not signed in (4.9), and not by another `claude` that the user starts in the tab. Test: `resume_then_clear_before_the_next_scan_clears_the_waiting_id`.

An older build from `main` does not know the field and drops it when it saves: the conversations that waited are then not resumed by any later start. It reads another data folder after the rename, so this matters only for developers.

Since Claude Code 2.1.285, `claude --resume` on a conversation that runs in the background opens the running session and no second copy ([resume a running background session](https://code.claude.com/docs/en/sessions#resume-a-running-background-session)). That is a second safety net, for an id that is itself running. The guard stays, because Rusterm does not know which version runs.

**`--resume X` when X went on in Y** opens X and not Y. This was tried on 2026-12-24 with Claude Code 2.1.358, with made-up conversations in a separate home folder and a stand-in for the API, in a terminal and with `-p`: the old part is shown, the next turn is written into the transcript of X, and Y stays as it is. That turn comes after the `continued-in` record, so from then on X counts as its own end and nothing leads to Y any more. So "Resume" and the notice in the tab (5.1) never name X when X went on.

**How the user gets it back earlier:** `claude agents` lists the background sessions, or `claude --resume <id>` in the tab. Sessions of a custom profile are not in that list. They need the folder in which they run, which is the old one for a conversation that went to the background before the move: `CLAUDE_CONFIG_DIR=~/.hangar/profiles/<id>/claude claude agents`. The README says both. The tab itself says it too (5.1).

### 4.7 The way back to 0.6.2

Possible as long as the old app and the old folder are there. The button "Open Hangar" on the failure screen and the command `rusterm move-back` do the same:

1. The tabs in Rusterm must be stopped ("Quit", "Stop all"), and rustermd gone. rustermd has the correction of #164: when it is gone, its tab programs and foreground jobs are gone.
2. No old window and no old hangard may run. If one runs, Rusterm names its tabs and stops nothing.
3. The guard asks for each id in the old file. 0.6.2 has no guard and resumes all of them at its start. While one is held or unknown, "Open Hangar" is off and the screen names it ([Rename-failed-after-background](https://claude.ai/artifact/1hWafRMdBVZFFcFcoskNNy#artboard-Rename-failed-after-background)). For a conversation of a custom profile, one more line gives the command with its folder ([Rename-failed-after-profile](https://claude.ai/artifact/1hWafRMdBVZFFcFcoskNNy#artboard-Rename-failed-after-profile)); `move-back` refuses for the same reason, with the same line for a profile. Its last sentence for the conversations is its own: "To use Hangar again, first end them: run claude agents."
4. Rusterm's file becomes `workspaces.json.returned-to-hangar`, or the next free number. Of a move that did not end, `incoming/workspaces.json` and `incoming/next.json` become `workspaces.json.incoming-returned-to-hangar` and `workspaces.json.next-returned-to-hangar`. The ids that only they have are listed.
5. The old file is restored (4.3).
6. The user opens Hangar. It opens the tabs of the moment of the move.

After a return, the next start of Rusterm shows the first screen and copies anew.

A build from `main` that saves in between drops the waiting ids (4.6), so those conversations are not in its file.

**What is different afterwards**

- Tabs, pins and workspaces that were made in Rusterm do not appear in Hangar.
- The old file has the ids that 0.6.2 knew, not those that step 5 found. An id can be outdated: Hangar then opens an earlier state of a conversation that went on elsewhere. `move-back` lists the newer conversations, each by the session in which it is now, to resume by hand; where that cannot be told it says so.
- Conversations of the **Default** profile are complete: both apps use `~/.claude`.
- Conversations of a **custom profile** are not. What was written after the move is only in `~/.rusterm/profiles/<id>`. Hangar shows the part up to the move, and continuing there makes two versions. Nothing is deleted. The newer one is opened with `CLAUDE_CONFIG_DIR=~/.rusterm/profiles/<id>/claude claude --resume <conversation>`. 0.6.2 itself has no profiles; this matters for a build from `main`.

**By hand, when Rusterm does not open at all.** For the stable channel. Each step has its check; if the check gives another answer, stop there.

1. Quit both windows, and choose “僅關閉視窗（保留 Sessions）” in each, so that no tab stops. Check that no line without `daemon`, `mcp` or another command is left:

       ps -axo pid=,lstart=,args= | grep -E '/(hangar|rusterm)( |$)' | grep -v grep

2. Look at an old hangard. This stops nothing:

       ~/Applications/Hangar.app/Contents/MacOS/hangar daemon status

   - "not running", and step 1 shows no line with `daemon serve`: go on with 3.
   - "not running", but step 1 shows `hangar daemon serve`: it does not answer. Look into `move.json`. With "stop sent": do the part "When “Check again” never goes on" below first. Without it, its tabs may still be working: see "hangard that never answers" in 4.2, and the next part.
   - It runs, its start time in step 1 is **before** the move, **and it shows `sessions=` with more than 0**: it is the original one, and **your tabs are still in it. Do not stop it.** Do 4 and 5, then open Hangar; it attaches to them.
   - It runs, started before the move and shows `sessions=0`: it lives and has no tab. It is not ending, because one that ends does not answer. Nothing can be lost: `~/Applications/Hangar.app/Contents/MacOS/hangar daemon stop`, then look again with both commands, and go on with 3.
   - It runs and started **after** the move: it has only tabs that were opened since then. Open Hangar, look at them, and close them yourself. Make the list of the next part. Then quit Hangar with “全部停止並離開”, look at the list again, and begin again with 1.
3. Look at rustermd: `~/Applications/Rusterm.app/Contents/MacOS/rusterm daemon status`. If it runs with tabs, they are still working. `rusterm daemon stop` ends **all** of them; do it only when their work is saved. If the program does not run at all, a restart of the Mac ends rustermd.
4. In the old folder, look first, then rename. `mv -n` never overwrites:

       cd ~/Library/Application\ Support/hangar && ls -l
       mv -n workspaces.json workspaces.json.hangar-by-hand
       mv -n workspaces.json.moved-to-rusterm workspaces.json
       ls -l

   The first `mv` is only for a `workspaces.json` that is there. If `ls` shows `….moved-to-rusterm.2`, there was more than one move. The highest number is the last one; use it in place of the second `mv`:

       mv -n workspaces.json.moved-to-rusterm.2 workspaces.json

   Check: `workspaces.json` is there, and has the size that the set-aside file had. If no set-aside file is there, copies are in Rusterm's folder, one for each move. The name has the time of the move:

       ls -l ~/Library/Application\ Support/rusterm/original
       cp -n ~/Library/Application\ Support/rusterm/original/workspaces-<time>.json workspaces.json
5. Take Rusterm's own file away, so that a later start of Rusterm does not resume the same conversations:

       cd ~/Library/Application\ Support/rusterm && ls -l
       mv -n workspaces.json workspaces.json.by-hand
       ls -l

6. `claude agents` shows which conversations still run in the background; for a custom profile, use it with `CLAUDE_CONFIG_DIR` (4.6). End those first that are in the tabs; Hangar would open them a second time. Then open Hangar.

**The programs of the tabs of an old hangard.** Do this before it is stopped by hand, because 0.3.0 and 0.6.2 do not end every program (4.2). It stops nothing. `<hangard>` is the process id of `hangar daemon serve` from step 1:

       LC_ALL=C ps -axo pid=,ppid=,pgid=,tpgid=,tty=,lstart=,args= | awk -v d=<hangard> '{l[NR]=$0; n[NR]=$5; k[NR]=($2==d); g[NR]=($3==$4); if ($2==d && $5!="??") t[$5]=1} END {for (i=1;i<=NR;i++) if ((n[i] in t) && (k[i]||g[i])) print l[i]}'

It shows the program of each tab and what runs in front in it: process id, parent, group, group in front, terminal, start time, program. Keep the window with this list open. After hangard is gone, wait 30 s, and compare each line with `LC_ALL=C ps -p <pid> -o pid=,lstart=,args=`. What has the same id **and** the same start time still lives: go on as in 3 below.

**When “Check again” never goes on.** A process of the list still lives, also after Rusterm tried to end it. `move.json` has the list: for each one its process id, its start time as `ps` writes it, its tab, and whether it is hangard, the program of a tab or a foreground job. The file is only read here.

**Only when `move.json` says "stop sent".** Otherwise no tab was told to end, and the tabs may still be working: end nothing, and see "hangard that never answers" in 4.2.

1. Show the list: `cat ~/Library/Application\ Support/rusterm/move.json`
2. For each process id, compare the start time and the program:

       LC_ALL=C ps -p <pid> -o pid=,lstart=,args=

   No line, or another start time: this process has ended, and the id may belong to another program now. **Do not touch it.**
3. The same start time, and it is the program of a tab or a foreground job: it was told to end and did not. Look at what it is. If its work does not matter any more, `kill -TERM <pid>`, and look again as in 2. Only if it still lives: `kill -KILL <pid>`. For a process of another user, put `sudo` before it. Its unsaved work is lost.
4. The same start time, and it is hangard: first do 3 for all tabs. Then the same two commands for hangard.
5. "Check again" in Rusterm, or open it again. It goes on when no process of the list lives.

A process that is not in the list is never ended here, also not a Claude conversation in the background.

### 4.8 Removing the old installation

Approved by the user on 2026-12-20: the app has no function for this. After the user has checked the tabs, the maintainer removes the old installation by hand.

Checked first:

- [ ] `rusterm daemon status` shows the expected number of tabs; pins, order and workspaces are right; the user has looked at the conversations
- [ ] No old window, no old hangard, no process with an old program path (also in `__claude-key` of a running `claude`) or `HANGAR_*` variables
- [ ] No old rush daemon with running commands
- [ ] `move.json` says that the move is finished, and `workspaces.json.moved-to-rusterm` is readable
- [ ] No unfinished Hive run, and no Hive worktree with changes
- [ ] Nothing in `~/.hangar/profiles` is still used; a profile that the old file does not name was **not** copied
- [ ] No tab has a waiting id (`rusterm tab list --json`), and no background conversation still runs in an old profile folder
- [ ] The places of section 6 are changed

Then, in this order:

1. `Hangar.app` goes into a ZIP in a private folder that Spotlight does not show (`ditto -c -k --sequesterRsrc --keepParent`). The ZIP is tested.
2. The app's registration and the app are removed, so that one app appears in Spotlight.
3. The link `~/.local/bin/hangar` is removed, so that no command `hangar` is left.
4. `~/Library/Caches/hangar` and what is left of `/tmp/hangar-*` are removed.
5. The old entry in the macOS privacy settings is removed by the user, if they want.

Kept until the user decides about each: the old data folder with the set-aside file, `original/` in Rusterm's folder, `~/.hangar`, Keychain items, Hive storage with its refs. Never touched: `~/Library/Application Support/Rush`, which can hold files of other origin.

The way back ends with step 2. Before that, the epic's criterion "one app in Spotlight, no command `hangar`" is not met, and that is intended.

### 4.9 Conversations of a custom profile

Claude Code keeps the conversations below the configuration directory, at `projects/<project>/<id>.jsonl`, where `<project>` comes from the working folder ([where transcripts are stored](https://code.claude.com/docs/en/sessions#where-transcripts-are-stored)). The copy has the same files below the new directory, and the working folder of a tab does not change. So `claude --resume <id>` finds the conversation there. For each saved id of a profile whose file exists in the old folder, it must exist in the copy; if not, the move fails before a tab stops. A conversation that has no file in the old folder either was deleted before and does not stop the move.

**A background conversation of a profile goes on in the old folder** and writes there after the copy. Its copy is then outdated. When the guard finds it free at a later start, Rusterm first compares the transcripts of its chain: if the copy is the beginning of the old file, the longer file is copied over it; "beginning" is judged by the size and the first and last 64 KB of the shorter one. Reading both files whole would be gigabytes at each start. This misses two files that differ only in the middle. Claude Code only appends to a transcript, so two that went on apart differ at their ends; if they are different in another way, the answer is "unknown". Only then it is resumed from the new folder.

Before the new sign-in, Claude Code shows `Not logged in · Please run /login` ([errors](https://code.claude.com/docs/en/errors#not-logged-in)). When the user signs in from another window with the same configuration directory, the session goes on by itself; before 2.1.286 on macOS it has to be started again. "Sign in" in the profile settings uses the same directory. **Not known:** whether Claude Code shows the conversation or first its sign-in screen, and whether it ends when the user cancels there.

Whatever it does, the id is safe: in a copied profile the waiting id is not cleared before the app has seen the profile signed in. If the resume did not work, the next cold start tries again.

### 4.10 Moving later, or again

"Start without them" gives Rusterm its own data, so it does not ask again. After the user has repaired the old file, or put `workspaces.json.v1.bak` or `workspaces.json.damaged-…` in its place:

1. Stop all tabs in Rusterm and quit it.
2. Run `rusterm move-in`. It takes the lock and checks that rustermd and the window are gone and that the old file can be read. If not, it says why and changes nothing.
3. It sets Rusterm's own file aside as `workspaces.json.before-move-<time>`, never over an existing file. Nothing is merged: the tabs that were made in Rusterm are in that file. The command says so and asks first, with the full name that the file then gets: "Rusterm's own tabs are not merged. Its file is set aside as <path>, not deleted. Move in now? [y/N]". The name is fixed when the question is asked. With `--yes` there is no question.
4. The next start shows the first screen.

The same command serves a user who comes back from Hangar with data in both places. `move-in` and `move-back` never delete a file. The user approved the texts of both commands on 2026-12-21, with the changes in PR #184.

## 5. Screens

Canvas "Hangar Design", page "Next 0.7.1: Rename to Rusterm" (until 2026-12-21 "Rename to Rusterm"). It also holds the five tab notices of 5.1. Each screen moves to a Current page with the pull request after which `main` shows it (`docs/design-versions.md`). For the screens of the move that is 9, because until then a build with the old names never shows them (section 7). The user approved all 20 screens and their texts on 2026-12-20. The screens are in English like the upgrade screens of today.

| Artboard | When it appears |
|---|---|
| [Rename-found](https://claude.ai/artifact/1hWafRMdBVZFFcFcoskNNy#artboard-Rename-found) | First start, old tabs run |
| [Rename-found-hangar-open](https://claude.ai/artifact/1hWafRMdBVZFFcFcoskNNy#artboard-Rename-found-hangar-open) | The same, and the Hangar window is open |
| [Rename-checking](https://claude.ai/artifact/1hWafRMdBVZFFcFcoskNNy#artboard-Rename-checking) | Steps 4 and 5 |
| [Rename-confirm](https://claude.ai/artifact/1hWafRMdBVZFFcFcoskNNy#artboard-Rename-confirm) | Step 6 |
| [Rename-progress](https://claude.ai/artifact/1hWafRMdBVZFFcFcoskNNy#artboard-Rename-progress) | Steps 7 to 12 |
| [Rename-done](https://claude.ai/artifact/1hWafRMdBVZFFcFcoskNNy#artboard-Rename-done) | Step 13 |
| [Rename-failed-before](https://claude.ai/artifact/1hWafRMdBVZFFcFcoskNNy#artboard-Rename-failed-before) | A failure before the stop was sent. All tabs run |
| [Rename-failed-after](https://claude.ai/artifact/1hWafRMdBVZFFcFcoskNNy#artboard-Rename-failed-after) | A failure after hangard is gone. The tabs were stopped |
| [Rename-main](https://claude.ai/artifact/1hWafRMdBVZFFcFcoskNNy#artboard-Rename-main) | Normal use with the new name |

Other states of the first start:

| Artboard | When it appears |
|---|---|
| [Rename-found-no-tabs](https://claude.ai/artifact/1hWafRMdBVZFFcFcoskNNy#artboard-Rename-found-no-tabs) | First start, old data, no old tab runs |
| [Rename-cannot-reach](https://claude.ai/artifact/1hWafRMdBVZFFcFcoskNNy#artboard-Rename-cannot-reach) | The old hangard does not answer. The approved screen "Cannot reach hangard", with the new name in the title |
| [Rename-file-unreadable](https://claude.ai/artifact/1hWafRMdBVZFFcFcoskNNy#artboard-Rename-file-unreadable) | The old file is damaged or has an unknown version |

Other texts in the same layouts, approved on the same day:

- **The old window runs its tabs itself**, on Rename-found-hangar-open: "**Hangar is still open.** Quit it first. Its tabs end when it closes."
- **A custom profile was copied**, gray line on Rename-done: "Sign in again in each profile that you added."

**Withdrawn:** "Some tabs may have ended. The others are still running in Hangar." It was approved, but it is never true: the stop ends all tabs (4.1, rule 6). Rename-still-stopping takes its place.

Screens that came out of the review, approved on the same day:

| Artboard | When it appears | New texts |
|---|---|---|
| [Rename-still-stopping](https://claude.ai/artifact/1hWafRMdBVZFFcFcoskNNy#artboard-Rename-still-stopping) | The stop was sent, and a process of the list still lives after the wait and the `SIGKILL`, or hangard did not accept the stop (4.2) | "Hangar was told to stop, but not all of its programs have ended yet." "**All tabs in Hangar are ending.** This can no longer be cancelled." "Check again" "“Check again” goes on with the move when they have ended. Do not open Hangar yet." "If it stays like this, restart your Mac and open Rusterm again." |
| [Rename-confirm-changed](https://claude.ai/artifact/1hWafRMdBVZFFcFcoskNNy#artboard-Rename-confirm-changed) | Step 9a found a difference | "Something changed since the last check. Nothing was stopped." |
| [Rename-hangar-opened](https://claude.ai/artifact/1hWafRMdBVZFFcFcoskNNy#artboard-Rename-hangar-opened) | Step 11 found a Hangar that was opened during the move | "Your tabs were stopped, but Rusterm did not open them yet." With tabs: "**Hangar was opened during the move.** Quit it and choose “僅關閉視窗（保留 Sessions）”, then try again." "Rusterm asks again before it stops the tabs that run there now." Without tabs: "… Quit it, then try again." and no last line |
| [Rename-failed-after-background](https://claude.ai/artifact/1hWafRMdBVZFFcFcoskNNy#artboard-Rename-failed-after-background) | Going back would open a conversation twice | "1 Claude conversation still runs in the background: a. Hangar would open it a second time." "To use Hangar again, first end this conversation with claude agents." |
| [Rename-done-not-resumed](https://claude.ai/artifact/1hWafRMdBVZFFcFcoskNNy#artboard-Rename-done-not-resumed) | The guard answered "unknown" | "1 Claude conversation was not resumed, because Rusterm could not tell whether it still runs: a. Rusterm keeps its ID and checks again at the next start." |
| [Rename-file-missing](https://claude.ai/artifact/1hWafRMdBVZFFcFcoskNNy#artboard-Rename-file-missing) | hangard runs tabs, and there is no old file | "The file with your workspaces and settings is missing." "Open Hangar once. Then quit it and choose “僅關閉視窗（保留 Sessions）”. Hangar writes the file from the tabs that are running. Then open Rusterm again." |
| [Rename-failed-after-profile](https://claude.ai/artifact/1hWafRMdBVZFFcFcoskNNy#artboard-Rename-failed-after-profile) | The same as Rename-failed-after-background, and the conversation belongs to a custom profile | One more line: "It belongs to the profile a. To see it there, run: CLAUDE_CONFIG_DIR=… claude agents", with the whole path |
| [Rename-own-file-appeared](https://claude.ai/artifact/1hWafRMdBVZFFcFcoskNNy#artboard-Rename-own-file-appeared) | The last rename of step 11 found a file in its place | "**Rusterm found workspaces that were not there before.** They were not overwritten." "Move the file workspaces.json out of the folder ~/Library/Application Support/rusterm, then try again." |

The reason in the second line of "Your tabs were not moved" can also be, approved too: "Rusterm could not copy your workspaces and settings: a file could not be read." and "… the copy is different from the original."

The lines of the check (no saved id, may not be resumed, could not check) are the approved ones of [restart-window.md](restart-window.md), with Rusterm as the name.

### 5.0 How the screens are run

The move has a window of its own (`src/move_view.rs`). One thread holds the `Mover` and does the work, so the window always draws. The window shows what this thread reports and sends it the buttons.

**Before a window opens.** A build with the old names looks at nothing and starts as always. Otherwise the program takes `move.lock`:

| Found | Then |
|---|---|
| Another Rusterm holds the lock | Its window comes to the front, and this start ends |
| The program was started below the old hangard (4.4) | It starts itself again with `open -n` and ends. A build that is not in an app bundle cannot do this: it says so and ends |
| Rusterm has its file, and nothing of a move is left | The lock is released; a start as always |
| No file, and no trace of the old installation | The same |
| The lock or its folder cannot be opened | When Rusterm has its file and nothing of a move is due: a start as always. Else the window of the move with the reason. An empty Rusterm would write a file of its own, and the tabs would never be offered again |
| `HOME` is not set | The start ends with code 1: there is no place to look, or to keep a file |
| Anything else | The window of the move |

**Small windows.** The artboards are 1280 by 800. In a smaller window the screen scrolls, and the buttons of the dialog stay in sight.

**Buttons that turn on by themselves.** While a screen waits for something outside (the old window is open, or a conversation keeps "Open Hangar" off), the thread looks again about once a second. Nothing else is looked at again without a press. A move that was confirmed and waits for the old window goes on by itself when that window is closed; the steps are shown from the stop on.

**Steps 12 and 13.** `commit` writes `after: "service"` to `move.json` together with `done`. Each value is written when the thing before it is finished:

| `after` | What is due |
|---|---|
| `service` | The window of the move imports the records of rush (`old_rush::start_importing`), notes the result, and **then** starts rustermd. rustermd starts the rush daemon with its first tab, so no other order is possible |
| `tabs` | The window of the move releases the lock, opens Rusterm again and closes. That Rusterm writes `report` and opens the tabs. The guard gets the time at which the old holders ended (4.6), and only at this one start: later writes are the user's own |
| `report` | The main window shows "Your tabs are now in Rusterm" in place of the tabs, until "Show my tabs". No key reaches a tab until then. Closing the window asks as always, over the report |
| nothing | A start as always |

A crash at any point goes on from the value that is written. When rustermd does not start, "The move did not finish" appears, and "Try again" begins with `service`.

**"Open Hangar" is on only when `move-back` would do it now.** The same check answers both (`Mover::way_back`), so there is no case in which a button promises more than the command. When the old hangard still runs tabs, the screen says that they are still running, not that they were stopped.

**"Start without them"** writes an empty file of Rusterm and opens Rusterm again. Nothing of Hangar changes, and `move-in` can move later (4.10).

**Texts that are not drawn.** They are made from approved ones for states that the artboards do not show:

| Where | Text |
|---|---|
| Rename-progress, before and after the stop | "Stop 9 tabs", "9 tabs stopped". Without running tabs the line is missing |
| Rename-failed-after, another reason than rustermd | "Your tabs were stopped, but Rusterm did not open them yet: \<reason>." |
| Rename-failed-after, tabs still run in Hangar | "Rusterm did not open your tabs yet: \<reason>." with the green line "**9 tabs are still running.** Closing this window does not stop them." |
| Rename-failed-after, and nothing is known of the tabs | The same sentence, "Rusterm did not open your tabs yet: \<reason>.", without a line about the tabs |
| Rename-own-file-appeared, and the tabs run or cannot be counted | "Rusterm did not open your tabs yet.", with the green line when they run |
| A failure before the stop, and the old file still has its other name | Not "Your tabs were not moved", which sends the user to Hangar, but the sentence for what is known of the tabs. The name of the file decides, not `move.json` (4.3.1, `restore`) |
| "Start without them" did not work | "The move did not finish", "Rusterm did not open your tabs yet: \<reason>.", "Close window", "Try again" |
| Rename-done | The sentence of 4.7 about a file that could not be merged, as a gray line |
| Everywhere | The plural of each line about a conversation, and the singular of each line about tabs |

### 5.1 The notice in a tab whose conversation was not resumed

Approved by the user on 2026-12-20. It is for **every** start, not only for the move: a tab whose conversation is held or unknown (4.6) becomes a plain shell, and the window has to say so.

It is the notice bar that a tab already has (`BannerView`, the place of "rush was not found"). It is above the terminal of that tab only, takes no keys and can be dismissed. It goes away when the conversation was taken up in the tab (4.6). When it was dismissed and the tab still waits, it comes back at the next start.

| State | Title | Text | Buttons |
|---|---|---|---|
| [Held by a background job](https://claude.ai/artifact/1hWafRMdBVZFFcFcoskNNy#artboard-Resume-background) ([narrow](https://claude.ai/artifact/1hWafRMdBVZFFcFcoskNNy#artboard-Resume-background-narrow)) | "This tab’s Claude conversation still runs in the background" | "It was not opened a second time. To open it here, run: claude attach \<job id>" | "Copy command", "Check again" |
| Held by another process | "This tab’s Claude conversation is still open somewhere else" | "It was not opened a second time. Close it there, then check again." | "Check again" |
| [Unknown](https://claude.ai/artifact/1hWafRMdBVZFFcFcoskNNy#artboard-Resume-unknown) ([narrow](https://claude.ai/artifact/1hWafRMdBVZFFcFcoskNNy#artboard-Resume-unknown-narrow)) | "This tab’s Claude conversation was not resumed" | "Rusterm could not tell whether it still runs. Only if you are sure that it has ended, run: claude --resume \<id>" (which id: below) | "Copy command", "Check again" |
| Free after a check | "This tab’s Claude conversation can be resumed" | "It no longer runs anywhere else." | "Resume" |

"Unknown" is a warning, the others are information. The states without a link of their own are on [Resume-states](https://claude.ai/artifact/1hWafRMdBVZFFcFcoskNNy#artboard-Resume-states).

- **Which id "unknown" names** ([#197](https://github.com/chrischeng-c4/rusterm/issues/197)): the **end** of the chain of the saved id (4.6), as "Resume" does. When the chain cannot be followed to its end, there is no command and no "Copy command" (decided by the user on 2026-12-24): a command with an older id would open the older part and hide the newer one from the tab. The tab goes on waiting for the saved id, and "Check again" stays. Once the tab shows the end, it keeps that one and the notice goes. "Check again" looks for the end again, so a conversation that went on meanwhile gets a new command. "Copy command" does the same before it copies ([#281](https://github.com/chrischeng-c4/rusterm/issues/281)): off the thread that draws, it follows the conversation to its end, copies the command for that one and shows it. When the end cannot be told, nothing is copied and the command goes.
- **Custom profile:** both commands begin with `CLAUDE_CONFIG_DIR=<folder>`. For `attach` it is the folder in which the job was found, which can be the old one (`~/.hangar/…`). For `--resume` it is always the folder of the profile, and there is a command only when that folder has the whole transcript of the id. In a tab of a profile, `claude` is the launcher of Rusterm, which sets the folder of the profile whatever the line says (`configure_with` in `src/auth.rs`). So a command with another folder would open a shorter copy, or nothing. The one exception is `claude attach`: there the launcher keeps a folder that the line gives when it is one that this profile has had (`~/.rusterm`, `~/.hangar` or `~/.hive`, `…/profiles/<id>/claude`), so the job in an older folder can be reached. No other folder is kept. The real profile id has 32 characters, so the command is longer than on the artboard.
- **Quoting:** the shown line and the copied line are the same. A folder below the home folder is written with a `~` that is **not** quoted, or the shell does not expand it. Any part after `~/` with a space or another special character is quoted as the shell needs it (`~/'a b'/claude`). The job id and the conversation id are checked first, as `resume_line` does today; an unsafe one gives no command and no "Copy command".
- **While it checks:** "Checking…" in place of "Check again", off. The check does not stop the window.
- **Nothing changed:** the text also says "Last checked at 14:32."
- **The prompt is not empty:** "Resume" is off, and the text adds "Resume is off: " and the reason that the Inspector gives today, for example "something is typed at the prompt; press Enter or Ctrl+C."
- The dismiss button has the name "Dismiss notice", as in the other notices.

**No button opens a conversation that may still run.** "Resume" appears only after the answer "free", and the guard is asked again when it is pressed. For the other states there is only a command to copy. The command for "unknown" can open a second copy when the user is wrong; without it, a conversation that can never be told would have no way back.

How it works:

- "Held" says who holds the conversation: the job id and its folder (`jobId` in the session file), or another process.
- A window that attaches to tabs that run on asks the guard for the waiting ones too, so the notice is there after a restart of the window. A conversation that was written in the last minute is watched first, in the background, and its notice comes then.
- **Not over the tab's own Claude** ([#257](https://github.com/chrischeng-c4/rusterm/issues/257)): a tab whose own conversation runs gets no notice about another one that it waits for, and a notice that is there goes when the conversation that was the tab's own then is seen in it. It goes on waiting, and the next start asks again. A limit: when that Claude ended while no window was open, the notice comes only at the start after. Another `claude` that the user starts in the tab by hand does not end the notice: it stays over that Claude until it is dismissed or the window restarts.
- "Resume" in the Inspector shows this notice in the tab when the guard refuses. The tab does not keep that conversation: it was only asked for, and the next start does not resume it there.
- When a job and the terminal that sent it to the background are both open, the job is named.
- "Resume" types only when the tab is still open after the look. A check copies no transcript into a profile.
- The window looks for a Claude in the folder of the profile only. After `claude attach` with another folder, the notice stays until it is dismissed.
- A check changes nothing else in the tab, whatever runs there. "Resume" is off then, with the reason.
- When the user typed into a tab before its free conversation was resumed at the start, the notice says that it can be resumed.
- The command is never cut off, also in a narrow window. The text of `BannerView` does not give up width, so only its box is used and the content is laid out in `src/resume_notice.rs`. `a_long_command_wraps` checks that layout with the real fonts, a real profile id and three widths. In a very narrow window the buttons go below the text.

Tests: `a_held_conversation_shows_the_attach_command`, `a_job_of_a_profile_names_its_folder`, `a_holder_that_is_no_job_is_not_called_background`, `an_unknown_conversation_has_no_resume_button`, `resume_asks_the_guard_again`, `a_dismissed_notice_comes_back_at_the_next_start`, `the_notice_goes_when_the_conversation_is_taken_up`, `a_reattached_waiting_tab_shows_the_notice`, `a_long_command_wraps`, `an_unsafe_id_gives_no_command`, `a_refused_resume_in_the_inspector_shows_the_notice`, `an_unknown_conversation_that_went_on_names_its_end`, `no_command_when_the_end_cannot_be_told`, `a_tab_whose_end_cannot_be_told_can_check_again`, `a_profile_gets_a_command_only_for_its_own_whole_transcript`, `the_command_of_a_profile_names_the_folder_that_its_launcher_sets`, `attach_keeps_a_known_folder_of_its_profile`, `a_command_that_has_gone_on_is_not_copied`, `a_command_whose_end_cannot_be_told_is_not_copied`, `no_command_when_a_folder_cannot_be_read`, `a_copy_that_fails_gives_no_command`, `the_tab_keeps_the_end_after_the_copied_command`, `a_check_names_the_new_end`, `a_reattached_tab_whose_own_claude_runs_has_no_notice`, `the_notice_goes_when_the_own_conversation_of_the_tab_comes_up`, `a_tab_that_took_up_its_second_conversation_has_no_notice_about_the_first`, and one that runs the copied line in rush, zsh and bash with a stand-in for `claude`, which must see the whole expanded path in `CLAUDE_CONFIG_DIR`: once with a plain folder and once with a space and a quote in it.

### 5.2 Opening the app while its tabs are still ending

Approved by the user on 2026-12-20, for [#175](https://github.com/chrischeng-c4/hangar/issues/175). "Cannot reach" says that the service does not answer, and Rename-progress speaks of the move, so neither fits. The layout is the same.

| Artboard | When it appears | Texts |
|---|---|---|
| [Start-still-stopping](https://claude.ai/artifact/1hWafRMdBVZFFcFcoskNNy#artboard-Start-still-stopping) | The old background program or a program of its tabs is still ending. Not for a wait of a moment | "Your tabs are still ending" "Rusterm was told to stop all tabs, and not all of their programs have ended yet." "Rusterm opens your tabs by itself when they have ended." "This can take up to 30 seconds." "Close window" |
| [Start-still-stopping-late](https://claude.ai/artifact/1hWafRMdBVZFFcFcoskNNy#artboard-Start-still-stopping-late) | The same, after the time limit | The first three lines, then "If it stays like this, restart your Mac and open Rusterm again." "Close window" "Check again" |

The 30 seconds in the text and the time limit in the code are one value. The limit and the second screen are for the background program. When it is gone and 30 seconds have passed since the stop, the window opens, also when a program of a tab or a `claude` still lives: the check before a resume (5.1) holds that one conversation back. What Claude Code runs in the background is not waited for. If the app cannot tell that the service is stopping, and it only does not answer, the screen "Cannot reach" stays. No tab is opened and no second background program is started while either screen is shown.

## 6. What is changed by hand

The app does not change these. The release notes list them:

- Shell files that use `HANGAR_*`, `TERM_PROGRAM` or `LC_TERMINAL` with the old name.
- Scripts, aliases and scheduled jobs that call `hangar`.
- MCP registrations in Claude Code, Codex and agy: remove the old server, add `rusterm mcp`.
- Permission lists that name `hangar_*` tools or `hangar` commands.
- Instructions and rules for agents that name the command, the app, the repository or the title of a session.
- Links to the skill folder `skills/hangar`.
- Other repositories: documents, scripts and CI that name Hangar, and rush.
- Privacy grants in System Settings, and API keys of profiles (section 3).
- Entries in the Dock and in login items.
- Git remotes of local clones. The redirect of GitHub works meanwhile.

## 7. Small pull requests

Tests come first in each one. New logic and mechanical renaming are never in the same pull request. `main` never mixes old and new outward names: everything that another program can see changes in **one** pull request (9).

| # | Kind | Content | Files it changes | Depends on |
|---|---|---|---|---|
| 1 | Refactor | One module with all names, old values: paths, sockets, variables, bundle ids, services, channel comparisons, product name in texts. A second set holds the new values and the old-installation names, not used yet. Empty modules for 3 to 7 | new `src/names.rs`; each place in `src/` that has such a value | none, **alone** |
| 2 | Refactor | The scripts take program name, app name and folders from one block at their top, old values | `scripts/`, `tests/bundle_*.rs`, `tests/rush_pair.rs` | none; with 1 |
| 3 | New logic | Find the old installation: files, sockets, processes by argument; matching of tabs (4.2). Reads only | new `src/old_install.rs`, `tests/old_install.rs` | 1 |
| 4 | New logic | The guard and the waiting id, at all three places (4.6) | new `src/resume_guard.rs`; `claude_session.rs`, `claude_scan.rs`, `resume_once.rs`, `stop_check.rs`, `start_claude.rs`, `daemon_upgrade.rs`, `store.rs`, `lib.rs`, `mcp.rs`, `cli.rs` | 1 |
| 5 | New logic | The move without a window: lock, steps 4 to 11, restore, `move-in`, `move-back`. Step 10 calls a small interface, `stop_old_rush(dirs) -> Stopped / LeftRunning(reason)`, whose signature comes in 1 | new `src/move_in.rs`, `tests/move_in.rs`; `src/cli.rs` | 3, 4 |
| 6 | New logic | The old rush daemon (4.5) behind that interface, and `--import-state` | new `src/old_rush.rs`; `src/rush_supervisor.rs` | 3 |
| 7 | New logic | The screens, written with the values of `names.rs`, and the start from an old tab (4.4). A build with the old names never shows them (below) | new `src/move_view.rs`, `src/move_view_tests.rs`; `src/lib.rs`, `src/main.rs` | 5, 6, approved screens |
| 8 | Mechanical | Library, types, modules, comments, test names. The program keeps its name: `[[bin]] name = "hangar"`. **No value, no visible text, no file name of the program changes** | nearly all of `src/` and `tests/`, `Cargo.toml`, `Cargo.lock`, `build.rs` | 1 to 7, **alone** |
| 9 | **The switch** | New values in `names.rs` and in the scripts, thread names, the paths, variables and commands in comments, name of the program, MCP names, protocol fields, version 0.7.1, `rush.pair` v0.7.1, CI. The list of allowed old names as a test, for `src/`, `tests/`, `scripts/` | `src/names.rs`, `Cargo.toml`, `Cargo.lock`, `rush.pair`, `scripts/`, `.github/workflows/`, `src/mcp.rs`, `src/build_info.rs`, the tests that name a value or `CARGO_BIN_EXE_hangar` | 8, **rush v0.7.1 released**, the trial on this branch passed; **alone** |
| 10 | Documents | README, AGENTS, skill folder, other documents. On the canvas, the Current and Next artboards show Rusterm where they name this app (2.7). The test for old names then covers all tracked files | `README.md`, `AGENTS.md`, `docs/`, `skills/`, `design/`, the list of the test | 9 |
| T | Trial | Section 8 as a script. Its first part, the behavior of the real 0.6.2, comes early | new `scripts/try-rename.sh`, new `tests/fixtures/` | first part: none. Second part: 7, the correction of #164, and rush v0.7.1 or a candidate of it by commit |

**At the same time:** 1, 2 and the first part of T. Then 3 and 4. Then 5 and 6. Then 7 with the second part of T. 8, 9 and 10 one after the other. Within each group no file appears twice.

**A build that still has the old names must not find itself.** Between 3 and 9 the program is called `hangar` and uses the old folder. When the current names equal the old-installation names, the search returns "nothing" before it looks at a file, a socket or a process, and `move-in` and `move-back` refuse. Test in 3, 5 and 7: `with_old_values_nothing_is_found`.

**While 8 is open, nothing else is merged**, also no fix. If a fix cannot wait, it is merged first, and 8 is made again: its replacements are a script in the pull request, so it is run again on the new `main` and not merged by hand. 9 is small after 1, 2 and 8, and has the same freeze. The branch of 9 is prepared before rush v0.7.1 is out; it is merged only after it.

**What the script of 8 does.** `scripts/rename-code.py [folder]` reads the Rust files as tokens, so that it can tell code, comments and strings apart. It finds its targets when it runs and has no list of places. A reviewer runs it on the parent commit and compares the result.

| Where | What it does |
|---|---|
| Identifiers | `hangard` becomes `rustermd`, `Hangar` becomes `Rusterm`, also inside longer names. If the new name is in the file already, it stops and changes nothing |
| Comments | The words `Hangar`, `hangard` and `hangar`, and names of the code. What names a value stays until 9 changes the value itself: a path, a variable, a file name, a command or other text in backquotes, text in quotes, a name that is also a string (`hangard_protocol`), "Hangar Preview". What means the old app or the history stays for good: "Hangar 0.6.2", "an older Hangar", "Hangar Material" |
| Strings | Stay, with two exceptions that follow an identifier: a name that a format string takes from the code (`{hangar}`), and the path of a renamed test (`tests::…`). Each one is printed, and so is a string that has the name of a renamed function in another form |
| Fields and variants of a type that is written to a file (`Serialize`, `Deserialize`) | It stops: the name is a value. Fields and variants of other types change and are printed, because `Debug` can show them |
| Files of the old installation: `old_*.rs`, `move_*.rs` in `src/` and `tests/` | `Hangar` means the old app there. Only the crate path, the type `Hangar` and a variable of this type change. A name that such a file shares with another one (`HangarRuns`) stays in both |
| `tests/fixtures/` | Not read. `record_window.rs` is built inside a clone of 0.6.2 by the trial |
| `Cargo.toml`, `Cargo.lock`, `tests/hangar_ui.rs` | Package `rusterm`, with `[[bin]] name = "hangar"`; the file gets the new name |

Everything is computed before the first file is written. The script prints each comment that still has the old name, as the list for 9. A few of them say "an old hangard" and mean the previous background program of this app, not the old installation; 9 changes those. The script and `tests/rename_code.rs` were removed in 10.

**The old app's behavior is pinned early.** The first part of T builds 0.6.2 from its tag and the hangard of 0.3.0 from its commit, and records each line of the table "Why the old file is set aside" and the answers to `Status` and `Shutdown`, and which programs live on after the stop. These recordings are the fixtures of 3 and 5. So the dangerous assumptions are tested before code depends on them. This has already corrected one: the old hangard does not end every program of its tabs (4.2).

What the tests must show. Some have a name here, because the review asked for exactly these:

| Pull request | Test | Shows |
|---|---|---|
| 3 | `a_hangar_outside_an_app_counts_as_a_window` | A build from the source is found |
| 3 | `an_older_layout_with_two_tabs_in_one_folder_loses_no_tab_and_no_id` | The layout is older than the file, two tabs with one folder were swapped |
| 3 | `a_different_number_of_tabs_matches_only_single_folders` | Rule 3 with the example of 4.2 |
| 3 | `the_workspace_name_of_a_session_is_no_match` | `SessionInfo.workspace` only helps |
| 4 | `a_cold_start_does_not_resume_a_held_conversation`, `…_an_unknown_one` | First place that resumes |
| 4 | `a_reopened_tab_does_not_resume_a_held_conversation`, `…_an_unknown_one` | Second place |
| 4 | `the_resume_button_does_not_type_a_held_conversation`, `…_an_unknown_one` | Third place |
| 4 | `the_end_of_the_chain_is_resumed_and_saved` | The saved id becomes the end |
| 4 | `a_chain_across_the_old_and_the_new_folder_is_joined`, `two_ends_are_unknown` | Chain for all folders |
| 4 | `a_transcript_whose_end_says_nothing_is_unknown` | `Tail::Beyond` |
| 4 | `an_unsure_claude_in_the_same_project_makes_it_unknown` | `Detection::Unsure` |
| 5 | `a_window_at_the_last_check_keeps_the_file_aside_until_it_ends` | 9a, window |
| 5 | `another_hangard_at_the_last_check_restores_the_file`, `a_changed_session_…`, `a_changed_id_…`, `no_answer_…` | 9a, each other line |
| 5 | `an_unreadable_process_table_restores_nothing` | 9a, last line |
| 5 | `a_lost_set_aside_file_is_restored_from_the_copy` | `original/` |
| 5 | `the_processes_are_on_the_disk_before_the_stop_is_sent`, `a_failed_write_sends_no_stop` | 9b |
| 5 | `after_a_crash_a_new_hangard_is_not_taken_for_the_old_one` | 9b, recovery |
| 5 | `a_gone_hangard_is_not_the_end_of_the_tabs` | 9b, waiting; also in the trial |
| 5 | `a_foreground_claude_is_recorded_and_waited_for`, `a_claude_that_needs_time_to_save_is_not_killed` | 9b, the list and the 30 s |
| 5 | `a_tab_that_ignores_sighup_is_killed_after_the_wait`, `a_foreground_job_that_ignores_sighup_is_killed_after_the_wait` | 9b, ending; also in the trial |
| 5 | `an_unrecorded_process_gets_no_signal`, `a_background_job_gets_no_signal` | Also one in the same process group |
| 5 | `a_reused_pid_gets_no_signal`, `a_process_of_another_user_gets_no_signal`, `an_unreadable_process_is_only_waited_for` | Conditions 1 and 2 |
| 5 | `nothing_is_signalled_before_the_stop_is_accepted` | Condition 3, also after a crash |
| 5 | `a_crash_during_the_wait_ends_the_same_processes_later` | 4.3, "stop sent" |
| 5 | `a_background_conversation_is_never_recorded` | By session file, by arguments, by parent |
| 4 | `a_surviving_child_of_an_old_shell_holds_its_conversation` | The last protection |
| 5 | `the_commit_fails_when_the_file_exists` | Step 11, both files are there |
| 5 | `a_committed_file_is_not_an_appeared_file` | A crash after the rename of step 11, before `move.json` says so |
| 5 | `a_second_move_keeps_the_copy_of_the_first` | `original/` |
| 3, 5, 7 | `with_old_values_nothing_is_found` | Not its own old installation |

All others:

- **1, 2:** the existing tests stay green, and no value is written outside the module or the block.
- **3:** the files of a 0.6.2 installation; version 1 and 2; damaged, missing and newer files; a silent socket; a deleted socket with a living hangard; another owner; a window without a control socket; `hangar mcp` is no window. Matching: a hangard of 0.3.0 without `tab_id`, after a `cd`, with a tab more and a tab less, with two tabs in one folder. No tab of the file is ever lost.
- **4:** X saved and job Y alive; Y saved and its terminal alive; more than 8 moves; a broken record; an unreadable file; a recent write; a profile whose job is in the old folder; each of the three places; each line of the table of the waiting id; resume and `/clear` at once.
- **5:** an interruption before and after **each** step, then the next start of both apps as in 4.3; an id, a session or a window that changes before 9a: nothing is stopped and the old file is back; a hangard that accepts the stop and does not end; a list that cannot be made; a request that does not arrive; a new `workspaces.json` in the way; a set-aside file that exists already; a full disk in 7 and in 11; a profile file that changes between the two copies; a second Rusterm; a crash while the lock is held; rustermd does not hold the lock; `move-in` after "Start without them".
- **6:** a stand-in daemon with protocol 1 and 2; process ids that do not match (no signal); a taken lock; rush 0.7.0 gets no new option.
- **7:** each screen and button in the harness, compared with the artboards; no "Open Hangar" while hangard lives or a conversation is held.
- **8:** no test changes its meaning. The reviewer runs the script on the parent commit and compares the result.
- **9:** a tab has the whole new set and no old name, also when Rusterm was opened from an old tab; an install beside an old app changes nothing of it; the version, the rush tag and the names belong together.

Until 9 was merged, `main` built a complete app with the old name.

### Acceptance criteria of the epic

| Criterion (#145) | Pull requests | Tests |
|---|---|---|
| An update from 0.6.2 keeps tabs, pins, order, workspaces, profiles, settings and conversation ids; tested with files of an existing installation | 3, 4, 5, 7, T | `tests/old_install.rs`, `tests/move_in.rs`: saved state before and after is equal; matching with a hangard of 0.3.0; the waiting id; trial steps 1 to 3 |
| A failed or interrupted move, also after a loss of power, leaves the old data untouched, and the old version still starts | 5, 7, T | Interruption before and after each step; the content of the old file is the same byte for byte; no file is overwritten; trial step 4 with the real 0.6.2 |
| Old and new app never on the same data; no conversation resumed in both | 3, 4, 5, 7, T | The guard at each place; step 9a; 0.6.2 started in each line of 4.3 types no `--resume`; the stand-in counts the starts for each conversation |
| The old background program stops only after the ids are saved and the user confirmed | 5, 7 | The order of steps 5 to 9b, with a failing save, with Cancel and with a change at 9a; no `Shutdown` without the press |
| Only one app in Spotlight for each channel, no command `hangar` left | 9, and the removal by hand (4.8) | Install beside an old app changes nothing of it; the two checks of 4.8 after the removal. **Not true between the update and the removal**, by decision |
| No visible text and no internal name uses the old name, except the reader of an old installation and the history | 8, 9, 10 | The search of all tracked files against the short list; complete with 10 |
| Settings of the user are not changed without being asked | 5, 9, T | The trial compares the shell and agent files of the temporary home before and after |

"Untouched" in the second line: the old `workspaces.json` gets another name and keeps its content, by the decision of the user in section 9.

## 8. Trial with a copy of an installation

Everything runs in temporary folders with its own `HOME`, sockets and runtime folders, without a window, and never against the real app, hangard, rush daemon or Claude. The programs take the base folder and the sockets as settings for this; a guard in the script ends the trial if a path is not below the temporary folder.

1. Build 0.6.2 from its tag and the hangard of 0.3.0 from its commit. Start one of them, and in a second run the other, in the temporary home with a copy of a `workspaces.json` with about 40 tabs, 8 pins and several workspaces. Names and paths are replaced.
2. Tabs run a program that ignores `SIGHUP`, a shell with a foreground job that ignores it, a shell with a background job, and a stand-in for `claude` in front that needs 5 s to end. After the move the first two are gone, the background job lives and got no signal, and the stand-in ended by itself. A stand-in for `claude` writes session files and transcripts with `continued-in` records, accepts `--resume`, notes each start, and can leave a background process in its own process group, without a terminal.
   Measured for both results: the process **lives on** (not opened again, named on the last screen) and the process **ends with the stop or during the wait** (resumed as usual, not named). Also: it ends after the last screen.
3. Run the move. Compare tabs, pins, order, workspaces, settings and ids. Each id was resumed at most once, and never while the first process lived.
4. Repeat with an interruption at each step of 4.3, and start both apps afterwards.
5. The way back, and then the move again.
6. rush 0.3.2, 0.3.3 and 0.7.0 as the old daemon.
7. **An agent in a sandbox**, for example Codex, may not write to `~/Library` and may not reach the daemon there. A command must still run. Record whether the gate and the telemetry work.

`scripts/try-rename.sh` does this: "old" makes the recordings of the first part, "move" runs steps 1 to 6 as cases, each with 0.6.2 and with the background program 0.3.0. The list is in `tests/fixtures/rename/README.md`. Its limits:

- The buttons are pressed in the state machine (`Mover`), not in the window of the move. The window has its own tests.
- A rush daemon of protocol 1 cannot say who uses it. While any service of Claude Code runs on the Mac, the move leaves that daemon running and says so (4.5). The trial accepts this result and checks that the daemon still runs.
- The records of the old rush daemon are imported in the first part of the trial, not after the move: the move only names their folder.
- 0.6.2 is opened after an interruption at each kind of state (the file set aside, during the restore, the tabs stopped, in the second round), not after each single point. `tests/move_in.rs` opens a made-up old app at all of them.
- Of step 7, a command of rush 0.7.1 runs in a sandbox that keeps it from its daemon. Without the daemon there is no gate and no telemetry. No real agent such as Codex is started.

A stand-in cannot answer four questions. They need a test account and the user's permission, or stay open until the real update:

- Whether a newer Claude Code than 2.1.353 still keeps its background service out of the terminal's process groups. The trial covers both results with stand-ins. No real background conversation is stopped for a test.
- Whether files below a copied profile folder contain its old absolute path, for example for plugins.
- What Claude Code shows for `--resume` in a profile that is not signed in (4.9).
- What macOS asks at the first start of the new bundle id.

## 9. Decisions

By the user, 2026-12-20:

| Decision | Reason |
|---|---|
| The old `workspaces.json` is set aside under another name before the tabs stop (4.2) | The only protection that works with the released 0.6.2 |
| The app has no function to remove the old installation. The maintainer does it by hand after the tabs were checked (4.8) | The way back needs the old app |
| Custom profiles are copied to `~/.rusterm/profiles`, and the user signs in again in each (3, 4.9) | Profiles that stay below `~/.hangar` would lose their conversations and sign-in, late and without a warning, when somebody deletes that folder; and two places would have to be supported for good |
| All 20 screens and their texts (5) | One sentence of them was withdrawn in the review, because it was not true |

No release has custom profiles. Only who used a build from `main` after 0.6.2 is affected. 0.6.2 does not write a version 2 file, so it does not lose the profiles in one; it also does not show them.

By this document, easy to change: the certificate `Hangar Local Signing` stays (2.7; renamed later, #458), API keys are entered again (3), Hive starts empty (2.3), and the MCP tools get the new name, because there is no alias (2.2).

## 10. Biggest risks

1. **One conversation in two processes.** Old app opened by mistake, a background process that goes on, or an old `claude` that did not end, because the old hangard does not make sure of it. Measures: the old file is set aside, Rusterm waits for the recorded programs and ends what is left (4.2), and the resume guard (4.6).
2. **Rusterm sends `SIGKILL` to programs that it did not start.** A mistake there would end something that belongs to the user. Measures: only processes of the list, with the same start time and user, only after the stop was accepted, one by one and never a group (4.2).
3. **All tabs stop once**, and unsaved work in running programs is lost. The user decides the moment.
4. **The mechanical pull request is large.** Measures: the names module first, no behavior in it, and nothing else open at the same time.
5. **Scripts and agents that still call `hangar`** fail after the removal. Section 6 lists the kinds. Nothing can find all of them.
6. **The fields that Claude Code writes are not documented.** The guard depends on them. When they change, its answer is "unknown", and conversations are not resumed by themselves instead of twice.
7. **Privacy grants are asked again**, perhaps in the middle of an agent's work. The last screen says it.
