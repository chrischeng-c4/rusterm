# Design versions

Issue: #189. Decided by the owner on 2026-12-21. Snapshots and corrections of 2026-12-22: #191, #214.

From 2026-12-29 on, the active design lives in **Folio** (project **Rusterm Design**). Earlier screens (through `design/v0.9.4/`) lived in one Claude Design canvas, **Rusterm Design**: https://claude.ai/artifact/1hWafRMdBVZFFcFcoskNNy, whose link never changes. Versions are kept in two ways: the canvas/Folio shows each screen's state, and git keeps a snapshot at each release that changes a screen.

## Why not one canvas per version

- Releases come several a day (0.4.0 to 0.6.2 on 2026-12-19). Most would copy 84 unchanged artboards.
- Two versions are designed at the same time (0.6.x fixes and the 0.7.1 rename). With a copy per version, a fix is made twice or lost in one copy.
- Documents and issues link to artboards. A new canvas per version breaks those links or leaves them on an old copy.

A copy of the whole canvas works (tried on 2026-12-21), but only as an archive: a copy runs on the newest release of the editor, so an old copy can look a little different later.

## Three states

Each artboard is on a page whose name gives its state. The state follows `main`, not the releases: what a release showed is in its snapshot in git.

| State | Pages | What is on them |
|---|---|---|
| **Current** | `Current: …`, one per area (Main window, Dialogs, Shell states, Telemetry and agents, Profiles, App lifecycle, and the move of the rename) | What `main` shows |
| **Next** | `Next <version>: <epic>`, for example `Next 0.8.1: Profile shortcuts (#218)`. Without a planned version: `Next: <subject> (<issues>)`, for example `Next: Terminal links (#116, #117)` | Screens that are not built on `main` yet: approved, or waiting for approval |
| **Archive** | `Archive` | Screens that were replaced, removed or never built. The title gives the reason, for example `(archived: removed in #62, last in 0.4.0)` or `(archived: never built, replaced by a button in App settings, #127)` |

`Explorations` holds comparisons that were never meant as a screen.

Rules:

- A new screen starts on a Next page, with `(waiting for approval)` at the end of its title. When the user approves it (step 3 of `AGENTS.md`), that mark is removed.
- The pull request that builds a screen moves its artboard from Next to the Current page of its area, and the artboard it replaces to Archive. The pull request says so, with the canvas version id after the move.
- An artboard that is built only in part stays on Next until all of it is on `main`. Today there is none: `Terminal-links` was the last, and its panel 3, the destination of an OSC 8 link, is built with #116.
- When a built screen differs from its artboard in details, the artboard stays on Current and an issue lists the difference. The known ones are in #227. The ones of #191 were drawn again on 2026-12-22.
- An approved screen that is dropped before it is built goes to Archive as `never built`, with the reason.
- An artboard is never deleted. A moved one keeps its link.
- No two artboards on one page overlap.
- Approvals are recorded in the document of the feature in `docs/`, with the artboard links, as today.

## At a release that changes a screen

A release that changes nothing on the screen skips these steps and says so in its notes. Because the pull requests already moved their artboards, Current shows the release when its tag is set on `main`.

1. Check that Current matches the tag: no built screen is left on a Next page, no Current artboard shows something that the release does not have, and no issue about such a difference (now #227) is open.
2. Write the canvas version id in the release notes: `Design: Rusterm Design, version <id>`. `get_artifact` gives it.
3. Read the source of every Current artboard and `project/canvas.json` from the canvas, and commit them under `design/<tag>/`, for example `design/v0.7.1/`, with their paths unchanged. This is the snapshot: the `.dc.html` files are the exact screens, and a diff between two tags shows what changed. They need the Claude Design runtime to render, so they are not previews.
4. Optional: export the Current pages as PNG with Share › Export in the canvas, by hand, and add them to the same folder.

A snapshot is history. It is never rewritten later, and the test for old names of the rename (`docs/rename.md` 2.7) does not search `design/v*/`. The same holds for the Stitch exports in `design/*.html` and `design/*.png`.

Tried on 2026-12-21: the 84 artboards and `canvas.json` read as 85 files, 1.41 MB, with the same sha256 as the canvas. The artboards use no uploaded pictures or fonts, only Google Fonts, so the source is complete.

## Snapshots

The optional PNG export was not made. In each, the `sha256` of each file was equal to the one that the canvas gave for that version.

Both were taken on 2026-12-22 while #227 was open, so both have the differences in details that it lists. Step 1 above asks for no such issue: these two are the exception. The third was taken on 2026-12-24, with #227 still open, so it is one too. The fourth, `design/v0.9.0/`, was taken on 2026-12-26, with #227 still open, so it is one too.

| Folder | Canvas version | Content |
|---|---|---|
| `design/v0.7.1/` | `1797950506-4583` | 68 artboards and `canvas.json` |
| `design/v0.8.0/` | `1797950517-70de` | 71 artboards and `canvas.json` |
| `design/v0.8.1/` | `1798044171-f0cd` | 74 artboards and `canvas.json` |
| `design/v0.9.0/` | `1798199336-3794` | 77 artboards and `canvas.json` |
| `design/v0.9.1/` | `1798353980-7685` | no folder: release 0.9.1 changes no screen. The 77 Current artboards have the same sha256 as in `design/v0.9.0/` (checked on 2026-12-27 with `list_files`), and the names are the same. `canvas.json` differs only by Next pages (agy, two tabs), which are not built yet |
| `design/v0.9.2/` | `1798368719-2b07` | no folder: release 0.9.2 changes no screen. The 77 Current artboards have the same sha256 as in `design/v0.9.0/` (checked on 2026-12-27 with `list_files`), and the names are the same. `canvas.json` differs only by Next pages, which are not built yet |
| `design/v0.9.3/` | `1798448489-0b95` | 87 artboards and `canvas.json` |
| `design/v0.9.4/` | `1798514028-419d` | 88 artboards and `canvas.json` |
| `design/v0.9.5/` | Folio (not Claude Design) | 4 interactive HTML snapshots from **Rusterm Design** in Folio: `ask-flow-466.html`, `ask-forward-499.html`, `ask-inspector-501.html`, and `msg-queue-510.html` (no PNGs) |

`design/v0.8.1/` has the differences that #227 lists and, not listed there yet, these of the three artboards of a tab that has not started (#217, `Next-resume-*`), compared with `e902aa3`:

- The rows of the tab list show a branch under each name. The app shows that line, as name and branch, only for a tab with a session name. Go to tab shows the folder and the branch.
- The rows say "Claude". The app says "claude".
- The texts say that the branch is the saved one. The app reads it from the checkout of the saved folder.
- The first look says that "Starting this tab…" stays until the shell has written its first screen. The app keeps it until the resume line is in the shell and the shell has written something.
- In the command line example, `msg send @all` and `tab read` answer as if `docs-site` had not been started by the two commands above them.

`design/v0.9.0/` was taken from the canvas version `1798199336-3794`. Its 77 artboards are the ones on a "Current: …" page; 73 are the same files as in `design/v0.8.1/` (same sha256 as the canvas gave), and four were read from the canvas: `Next-start-without-answer`, `Next-profile-shortcuts`, `Next-ime-composition` and `Terminal-links`. `Profiles-switcher` of `design/v0.8.1/` is not in it: `Next-profile-shortcuts` replaced it (#220), and it is in the archive of the canvas. Every file's sha256 equals the one that `list_files` gave for that version. It has the differences that #227 lists, and these, which the comments of #227, #380 and #381 name:

- The three `Next-resume-*` artboards (#217, now on "Current: Shell states") against `main`: the five points of the comment of #227 that compares with `e902aa3`. Points 3 and 4 were accepted by the owner on 2026-12-23 (#254). Points 1, 2 and 5 were not compared with `main` again for this snapshot.
- `Next-start-without-answer` (#352): built in #368 and #381, moved to "Current: App lifecycle". #381 compares the three pictures with the artboard; no difference is known.
- `Next-ime-composition` (#225, built in #339) and `Terminal-links` (#116 and #117, built in #282 and #286): both on "Current: Shell states" with their Next names. #380 says that ⌘ shows no link under composed text. That was not compared with the artboard.
- `Next-profile-shortcuts` (#218, built in #220) and `Next-context-*` (built in 0.8.1) are on Current pages under their Next names. The names stay until a later change.

`design/v0.9.3/` was taken from the canvas version `1798448489-0b95`, on 2026-12-28. Its 87 artboards are the ones on a "Current: …" page: 77 are the same files as in `design/v0.9.0/` (same sha256 as the canvas gave), and ten were read from the canvas, of two tabs with one conversation (#291), agy (#412) and the questions of agents (#466, #469), under their Next names. #227 is open, so this one is an exception too. `Next-pane-name` is not in it: the change of a name in the window is not in 0.9.3.

Check before the snapshot: no built screen is on a Next page. The one Next page with screens is "Next: Fold quiet tabs (#279)", and #279 is open. Three Next pages are empty now, because their screens are built: "Next: Terminal links (#116, #117)", "Next 0.8.1: Text being composed (#225)" and "Next: The first picture without an answer (#352)". Their names are out of date; no artboard was moved for this release.

`design/v0.9.4/` was taken from the canvas version `1798514028-419d`, on 2026-12-29. Its 88 artboards are the ones on a "Current: …" page (89 files with `canvas.json`): 87 are the same files as in `design/v0.9.3/` (same sha256), and `Next-pane-name.dc.html` (#471, built in #485) was moved from "Next: The name of a tab (#471)" to "Current: Main window". #227 is open, so this snapshot is an exception too; in particular, the older `Dialogs/Tab-settings.dc.html` lacks `NAME`, and `Next-pane-name.dc.html` is authoritative.

From 2026-12-29 on, new designs live in **Folio** (project **Rusterm Design**), not in the Claude Design canvas. `design/v0.9.5/` holds all four interactive HTML sources read from Folio (each matching the SHA-256 recorded by Folio; no PNGs):

- `#466` (vertical option rows, single-choice advance, and arrow navigation): `design/v0.9.5/ask-flow-466.html`, from Folio **Rusterm Design** asset `design-rusterm-ask-flow-466` version `1` (SHA-256 `f6edb5f2538d6ba35692712bbaf339352d1451cf5eb4b54d3e4eb295be4315fc`).
- `#499` (workspace console question forwarding): `design/v0.9.5/ask-forward-499.html`, from Folio **Rusterm Design** asset `design-rusterm-ask-forward-499` version `1` (SHA-256 `7eda55b8da3abd11960397989221594d241e8e0e5872c28cd3f5e529d48e2410`).
- `#501` (questions in Tab Inspector and narrow overlay): `design/v0.9.5/ask-inspector-501.html`, from Folio **Rusterm Design** asset `design-rusterm-ask-inspector-501` version `1` (SHA-256 `6d3cdc4860af7b8e6f65db65fb9b0a622291907db049639701d6ee2b5bd7b8a3`).
- `#510` (message queue in Tab Inspector `Overview`): `design/v0.9.5/msg-queue-510.html`, from Folio **Rusterm Design** asset `design-rusterm-msg-queue-510` version `1` (SHA-256 `1376c78d4787780f108763df734cb0e1d2360dd16387ec419bf14f0b15732cc9`).

`design/v0.7.1/` was taken after 0.7.1, from the artboards as corrected for #191. To keep it to what 0.7.1 showed, the source of `v0.7.1` was compared with the source of 0.8.0 (`8047afc`), and:

- Three artboards of screens that 0.7.1 did not have are left out: `Dialogs/App-settings-claude-skills` (the switch of #203), `Next-context-inspector-model` and `Next-context-tab-list` (#209).
- The notice of the shell fallback has the words of 0.7.1. The words "in the app," of #207 were drawn after this snapshot.
- The corrections from the review of the pull request (shortcut bar, context row, Inspector button, texts of the Telemetry view, the workspace dialogs) show parts that are the same in `v0.7.1` and `8047afc`, so both snapshots have them.
- It has **no artboard for App settings**. The one with the card of #203 shows a switch that 0.7.1 did not have, and the older one, on Archive, lacks buttons that 0.7.1 had.
- `canvas.json` is the index of that canvas version, unchanged. It also lists the three artboards above and the Next and Archive ones, whose files are not in the folder.

## The name in the artboards

Many Current artboards show the name Hangar. The Current and Next artboards where it names this app were renamed to Rusterm on 2026-12-22 (#162), after the release of 0.7.1. The snapshot `design/v0.7.1/` is taken from the renamed artboards. Where an artboard names the old installation, for example "Hangar tabs found", it stays. Archive artboards are not rewritten.

## History

- Until 2026-12-18 the design was in the Stitch project "Hangar Design". The files in `design/*.html` and `design/*.png` are exports from that time. They are history and are not updated.
- 2026-12-18: ported to Claude Design.
- 2026-12-21: the canvas became "Rusterm Design" and got the Current, Next and Archive pages. `docs/rename.md` planned the new title for Rename 10 (#162). It was set early, because the link does not change. The other documents get the new name in Rename 10.
- There is no snapshot of 0.6.2 or earlier: the canvas keeps no history that can be read. The first snapshot is `design/v0.7.1/`.
