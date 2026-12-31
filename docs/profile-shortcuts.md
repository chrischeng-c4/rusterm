# Profile shortcuts

Issue: #218. Implemented (`src/profile_keys_tests.rs`). The keys and the version were decided by the owner on 2026-12-22.

Design: [Profile switcher with shortcuts](https://claude.ai/artifact/1hWafRMdBVZFFcFcoskNNy#artboard-Next-profile-shortcuts), approved by the owner on 2026-12-22 (historical Claude Design reference; active UI design now lives in Folio project `Rusterm Design`).

## Keys

| Key | Action |
|---|---|
| `⌃⌘1`–`⌃⌘9` | Profile 1 to 9, in the order of the switcher; Default is 1 |
| `⌃⌘↑` `⌃⌘↓` | Previous, next profile, around the ends |

They are the workspace keys (`⌘1`–`⌘9`, `⌘↑` `⌘↓`) with `⌃` added. Not included: a key that opens the switcher, keys that the user can change, and profiles after the ninth by number.

## Why `⌃⌘`

- No shortcut in `src/lib.rs` uses Control with Command.
- `input::encode` sends no chord with Command to the program, so no terminal program loses a key.
- With Zhuyin the digit keys can report a symbol. Surface (`key_stroke.rs`) looks up the ASCII key again for a chord with Command, but not when Option is held too. So `⌃⌘1` can match and `⌘⌥1` probably cannot. The existing `⌘⌥T` may have that problem; it is not part of this issue.

These points come from reading the code. Not checked yet: the default shortcuts of macOS, shortcuts of other apps, and the keys in a real window.

## Behaviour

- A number without a profile, the number of the current profile, and every key with only one profile: nothing changes, and the focus stays.
- A switch does the same as a click in the switcher. The profile shows the workspace and tab that were last selected in it, and the terminal gets the focus. The tabs of the other profile keep running.
- A saved tab that has not started ([restart-window.md](restart-window.md), "Resume a tab when it is first shown") starts, as after a click: only the selected tab of that profile, and only once. Keys pressed fast show each profile on the way, so the selected tab of each one starts too. There is no wait before a start, as there is none for tabs and workspaces. Only the last tab gets the keyboard.
- A dialog blocks the keys, also the question before a restart. That question now blocks `profile.select` of the control socket too, as other dialogs did. An open menu closes and the profile changes. The current private sign-in terminal keeps only its own keys.
- With the cursor in the workspace filter the keys work. Each profile keeps its own filter.
- During the composition of a character no shortcut works, as today.
- While `rustermd` is asked whether a profile can be removed, the page with the question is still open, so the keys do nothing and the removal goes on.
- A switch also clears the search marks on the tab that is left and ends the sampling for the telemetry panel. The same holds when a new profile is created, which goes to that profile. Before, both stayed on after a click in the switcher; a test showed it.

## What the user sees

- Switcher menu: `⌃⌘1` to `⌃⌘9` at the right of the first nine profiles. No marks with one profile. A long name is cut before the mark.
- Shortcut bar: `⌃⌘1-9 Profile` after `⌘1-9 Workspace`, with two or more profiles and a window of at least 1180 px. The plan said 1000 px, but it does not fit there. Measured with the real fonts, the hints and the size of the terminal take about 850 px, and the bar is beside the sidebar: with its 264 px and the margin the window needs about 1120 px. Below 1180 px the bar is as before. The owner agreed on 2026-12-22. An open search bar or telemetry panel adds a hint for `Esc` of about 100 px, so the profile hint is then there only from 1280 px.
- No message after a switch: the switcher, the sidebar and the tabs change at once.
- The two profile buttons (two short names) have no room for marks and stay as they are; the menu behind `⋮` shows them.

## Tests

In `src/profile_keys_tests.rs`, written before the code and after the approval of the artboard: each point of "Behaviour" and "What the user sees", the order and the wrap with one, two, three and ten profiles, a Zhuyin symbol for a digit through `key_stroke`, and the bar at 1179, 1180 and 1280 px. In `tests/start_on_show.rs`: a tab that has not started, and a profile that is only passed. In `tests/small_waits.rs`: the order of the switches of the telemetry panel, and a removal that waits. The room for the texts is measured with the fonts of the window. The acceptance criteria are in #218.

By hand in a real macOS window: every key, with an English layout and with Zhuyin.
