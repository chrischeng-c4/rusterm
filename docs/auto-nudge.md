# Auto-Ask Nudge (`AskUserQuestion`) Specification

Rusterm can automatically nudge a Claude Code session when it finishes a turn (`Working -> Done`, non-`BlockKind::Question`) with a plain-text choice or decision question that should have been presented through Claude Code's structured `AskUserQuestion` tool.

## 1. Four-Tier Feature Flags (App → Profile → Workspace → Tab)

Rusterm organizes toggleable behaviors under an extensible **Feature Flags** architecture (`GlobalFeatureFlags` at App level, `FeatureOverrides` at Profile, Workspace and Tab levels) so future features plug into the same UI list, persistence, and inheritance chain while keeping out-of-the-box defaults clean. `auto_nudge` is the first flag in this list:

| Level | UI Surface | Type | Allowed Values | Default | Semantics |
|---|---|---|---|---|---|
| **App (Global)** | App Settings (`⌘,` / sidebar `Settings`) → `Feature flags` list | `GlobalFeatureFlags` (`bool` per flag) | `Off` (`false`) / `On` (`true`) | `Off` (`false`) | Out-of-the-box app default (no `Inherit` state at Global). |
| **Profile** | Profile settings → Feature flags | `FeatureOverrides` | `Inherit` / `On` / `Off` | `Inherit` | Falls back to App Settings. |
| **Workspace** | Workspace Settings → `Feature flags` list | `FeatureOverrides` (`FeatureFlag` per flag) | `Inherit` / `On` / `Off` | `Inherit` | `Inherit` delegates to the Profile; `On`/`Off` overrides for this workspace. |
| **Tab** | Tab Settings (Session title header → `Feature flags` list) | `FeatureOverrides` (`FeatureFlag` per flag) | `Inherit` / `On` / `Off` | `Inherit` | `Inherit` delegates to Workspace; `On`/`Off` overrides for this tab. |

### Effective Resolution

```rust
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FeatureFlag {
    #[default]
    Inherit,
    On,
    Off,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GlobalFeatureFlags {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub auto_nudge: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeatureOverrides {
    #[serde(default, skip_serializing_if = "FeatureFlag::is_inherit")]
    pub auto_nudge: FeatureFlag,
}
```

All 54 combinations of App (2) × Profile (3) × Workspace (3) × Tab (3) follow the same rule. Resolve the first explicit value in this order.

1. Tab overrides its workspace.
2. Workspace overrides its profile.
3. Profile overrides App Settings.
4. App Settings provides the final boolean, initially off.

## 2. Persistence (`workspaces.json`, `VERSION = 2`)

Legacy v1 workspaces migrate to Default with profile overrides set to Inherit. Rusterm keeps a v1 backup.

- `Saved.features: GlobalFeatureFlags`
- `SavedDesk.profile.features: FeatureOverrides`
- `SavedWorkspace.features: FeatureOverrides` (`#[serde(default, skip_serializing_if = "FeatureOverrides::is_default")]`)
- `SavedTab.features: FeatureOverrides` (`#[serde(default, skip_serializing_if = "FeatureOverrides::is_default")]`)

### Tab Lifecycle Guarantees

- **New workspace / new tab**: always initialized to `FeatureOverrides::default()` (all `Inherit`).
- **Soft-close (`⌘W`) & Reopen (`⌘⇧T`)**: `ClosedTab` preserves `features: FeatureOverrides` across both live grace-pool revival (within 60s) and cold reopen, then re-syncs the effective values to `rustermd`.

## 3. GUI ↔ `rustermd` Daemon Synchronization

`AutoNudgeEngine` runs inside the background `rustermd` PTY daemon (`rusterm-auto-nudge` worker thread, `Condvar`-driven, completely off the UI thread).

- **Source of truth**: The 4-tier flags live in GUI state (`Rusterm` + `store.rs`). `rustermd` maintains `global_enabled: bool` and `session_enabled: HashMap<u64, bool>`.
- **Sync triggers**: Whenever Global, Profile, Workspace, or Tab `auto_nudge` changes, when a new tab attaches, when a tab is reopened, or when GUI re-attaches to an existing `rustermd`, GUI sends `SetAutoNudge { global: Option<bool>, sessions: Vec<(u64, bool)> }`.
- **Immediate cancellation on disable**: If a session's effective value transitions `true -> false` while a 1.5s debounce is pending, `AutoNudgeEngine` clears `pending = None` immediately so no stale nudge can fire.
- **Detached background execution**: When the user quits GUI via the Quit Choice Dialog with **Detach (Keep running in background)**, `rustermd` retains each session's last synced effective flag.
- **One tab cannot stop the others** (#347): one thread looks at the tabs, one after the other. When a look fails (a panic in the code that reads the tab), only this look ends. The nudge that was due is dropped, so nothing is tried again without a pause, and the next turn of the tab is looked at as any other. The locks go on too, and the engine keeps what it knew. The failure is one line on the error output of `rustermd`, with the number of the tab and the place in the code. The message that Rust writes by itself is kept back during a look, because it can quote the text of the tab. A `rustermd` that the window started has no error output, so the line is seen only when it was started by hand.
- **Notice feedback loop**: When `rustermd` actually sends a nudge, it emits `DaemonEvent::AutoNudgeFired { id, reason, debounce_ms }` so the GUI displays the 40px inline notice strip on that tab.

## 4. Transcript Discovery & Performance (`src/claude_session.rs`)

1. **Exact `session_id` lookup**: Uses Rusterm's zero-subprocess `libproc` detection (`~/.claude/sessions/<pid>.json`) to resolve the tab's exact Claude Code `session_id`, then reads `~/.claude/projects/<encoded-cwd>/<session_id>.jsonl` directly.
2. **Fallback**: If `session_id` is unavailable or that file gives no turn, the trailing terminal lines of the tab (`from_tail_lines`). The newest `.jsonl` of the folder is not taken: with two tabs in one folder it can be the message of the other one (#468).
3. **Tail-seek JSONL reading**: `extract_latest_assistant_turn_from_file` seeks to the last `256 KiB` of the `.jsonl` file (expanding only if no assistant record is found) rather than loading multi-megabyte transcripts into memory on every turn.

## 5. Classification, Debounce & Anti-Loop Rules (`src/auto_nudge.rs`)

- **Trigger**: Only on `Program::Claude` transition `State::Working -> State::Done` with `block_kind.is_none()`.
- **Debounce**: `1500 ms` (`DEFAULT_DEBOUNCE`). Cancelled immediately on any human input (`user_input_seq` increment), state change away from `Done`, `BlockKind::Question`, or flag disable.
- **Anti-loop**:
  - Never nudges the same `turn_key` (JSONL `uuid` / `message.id` or tail hash) twice.
  - At most **1 nudge between human inputs** (`nudged_since_human_input`), reset only when the user types or Claude enters `BlockKind::Question`.
  - Never nudges if `turn.used_ask_user_question == true`.
  - Never nudges (and asks no judge) after a user confirms **Tell the agent to stop** (`stopped`, #537) on a question from that tab, until the next user input (`user_input_seq` increment) or next message delivered/taken on that tab. The window keeps stopped originating tabs in the existing `asking` list sent to `rustermd` via `SetAutoNudge`, so no new daemon message is required and older `rustermd` processes keep working.
- **The user's draft**: types only when `check_box_state` ([message-and-draft.md](message-and-draft.md)) reports the Claude Code input box as empty (`Content::Empty`, bracketed paste on, and no stashed draft). With a draft, a stashed draft, bracketed paste off, or an unreadable box, this nudge is skipped and no notice is sent. An open menu blocks delivery only beside a draft; an empty, unstashed box is still treated as empty (matching delivery). Auto-Ask holds back user keys with `hold_input` across the paste, the 35 ms pause, and Enter, re-checking inside the hold (including behind any earlier hold) that the program still runs, no user key arrived since the decision, the tab is still `Done` with nothing asking, and the box is empty. Its paste and Enter do not increment `user_input_seq`, and the `AutoNudgeFired` notice is emitted only after Enter is written. Whether Claude Code ever shows an open menu beside an empty box has not been shown.
- **Fail-closed exclusions (checked first)**:
  - Manual terminal command checklists (`! <cmd>`, `run manually`, `手動執行`, `請在終端機執行`).
  - Explicit plain-text fallback explanations mentioning `AskUserQuestion`.
  - Polite sign-offs（「還有什麼需要幫忙的嗎」「let me know if you need anything else」等）。
- **Positive triggers (tightened to reduce false positives)**:
  - Explicit choice prompts（「請回「」「請選擇」「要選哪個」「which option」「please choose」等）。
  - `Option A`/`Option B` or `Option 1`/`Option 2` pairs **only when paired with a question mark (`?`/`？`) or explicit choice prompt** (prevents false positives on technical prose discussing options).
  - Option list (`>= 2` numbered/lettered/bulleted items) adjacent to a trailing decision question (excluding generic summary + "這樣可以嗎？" / "looks good?" sign-offs).
  - Direct binary proceed/confirmation questions（「要繼續嗎」「要我直接…嗎」「Should I proceed」等）。

## 6. UI & Design References

Historical design references (active UI design now lives in Folio project **Rusterm Design**): Claude Design canvas **Rusterm Design**: https://claude.ai/artifact/1hWafRMdBVZFFcFcoskNNy
The screens were ported from the Stitch project `projects/1243902359836146073`. That project is a reference only and is not updated any more.

- **App Settings Dialog (`⌘,` / sidebar `Settings`)**: `Feature flags` section + scalable flag list; each flag has a 2-segment (`Off | On`) control with sensible out-of-the-box defaults.
- **Profile settings** shows the inherited App value and provides Inherit, On and Off.
- **Workspace Settings Dialog**: Workspace metadata (`Folder`, `Name`) + `Feature flags` section + scalable flag list; each flag has a 3-segment (`Inherit | On | Off`) control showing the inherited Profile value.
- **Tab Settings Dialog (Context Row tune/settings button or status pill)**: Session title header (`rusterm · main · Claude`) + `Feature flags` section + scalable flag list; each flag has a 3-segment (`Inherit | On | Off`) control showing the inherited Workspace/Profile/App value.
- **Inline Notice Strip (40px, above terminal pane)**: Shown when `AutoNudgeFired` is received (`Auto-nudged → AskUserQuestion (1.5s)` + `anti-loop 1/1` chip + dismiss `×`).
- **Quit Choice Dialog**: Lets the user choose **Detach (keep `rustermd` sessions alive)** vs **Quit all** vs **Cancel**.
- **Floating `! <cmd>` Run/Copy Overlay Pill**: Height scaled to `cell_height.clamp(22.0, 28.0)` and vertically centered on `start_row..=end_row` so its midline aligns with the command row.

### Artboards & Exported Previews

- **Main Window — Auto-Ask Context Row, Inline Notice Strip & Aligned `! <cmd>` Pill**:
  - Artboard: https://claude.ai/artifact/1hWafRMdBVZFFcFcoskNNy#artboard-Auto-ask-main (ported from Stitch screen `8aa7466daae548b5a076f6df17113f1a`)
  - Exported previews: `design/auto-ask-main-window.html`, `design/auto-ask-main-window.png`
- **App Settings Dialog — Global `Feature flags` List (`Off | On`, `⌘,`)**:
  - Artboard: https://claude.ai/artifact/1hWafRMdBVZFFcFcoskNNy#artboard-Dialogs-App-settings-claude-skills (the first one, `Dialogs-App-settings`, ported from Stitch screen `050e7fceadef428a8b91bb43dd44de2a`, is on Archive since #203)
  - Exported previews: `design/app-settings-dialog.html`, `design/app-settings-dialog.png`
- **Workspace Settings Dialog — Workspace `Feature flags` List (`Inherit | On | Off`)**:
  - Artboard: https://claude.ai/artifact/1hWafRMdBVZFFcFcoskNNy#artboard-Workspace-worktree-location (the first one, `Dialogs-Workspace-settings`, ported from Stitch screen `95f8731edfc7459c9c02e9f2eb6e8ddb`, is on Archive since 2026-12-22)
  - Exported previews: `design/workspace-settings-auto-nudge.html`, `design/workspace-settings-auto-nudge.png`
- **Tab Settings Dialog — Session Title + Tab `Feature flags` List (`Inherit | On | Off`)**:
  - Artboard: https://claude.ai/artifact/1hWafRMdBVZFFcFcoskNNy#artboard-Dialogs-Tab-settings (ported from Stitch screen `46a99edcc08c43b6a79539a6b09f7a21`)
  - Exported previews: `design/tab-settings-dialog.html`, `design/tab-settings-dialog.png`
- **Quit Choice Dialog (`rustermd` Detach vs Quit all)**:
  - Artboard: https://claude.ai/artifact/1hWafRMdBVZFFcFcoskNNy#artboard-Dialogs-Quit-hangar (ported from Stitch screen `073bfff5bcbd4f44ab3ab98813656974`). It is archived: it was never built in this form. The dialog on `main` is https://claude.ai/artifact/1hWafRMdBVZFFcFcoskNNy#artboard-Restart-quit-dialog (active UI design now lives in Folio project `Rusterm Design`).
  - Exported previews: `design/quit-choice-dialog.html`, `design/quit-choice-dialog.png`

## 7. A model judges before Auto-Ask (#468)

The word patterns of section 5 cannot tell a question that needs the user from one
that the agent can decide alone. With the judge, a small model sorts the last
message of the agent first. Design: artboard
[Next-question-judge](https://claude.ai/artifact/1hWafRMdBVZFFcFcoskNNy#artboard-Next-question-judge).
It works for Claude Code only; `agy` and Codex follow with #416 and the work on Codex.

### Settings

Both are App settings, in the dialog **Auto-Ask** (App settings → *Judge and more*).
Workspaces and tabs override only whether Auto-Ask is on, as before.

| Setting | Values | Default |
|---|---|---|
| Who judges whether you are needed | **Rules only** (the word patterns) / **Claude Haiku 5.5** | Rules only, also for a user who had Auto-Ask on |
| When the agent can decide it alone | **Tell it to decide** / **Leave it to me** | Tell it to decide |

Each judged question uses the plan of the user: about 1000 tokens in and 70 out.
Only a message in which the rules see a sign of a question causes a call.

### The order

1. All checks of section 5 come first: the switch, the turn, the anti-loop, the turn
   that used `AskUserQuestion`. A message with a command for the user, a fallback
   explanation or a polite closing is left alone, as before, and no call is made.
2. **A sign of a question** is a `?` or `？`, one of the choice prompts of section 5,
   or words that wait for the user (`請回`, `請告訴我`, `let me know which`,
   `wait for your`, `say the word`). Without one, nothing happens and no call is made.
3. The judge sorts the message into **you are needed**, **the agent can decide it
   alone** or **no question**.
4. The rules outside the model **win over its answers**, with two lists, as the two
   mistakes cost differently. Both are in `src/judge.rs`, look at the whole message
   and not only at the part that the model got, and read English and Chinese of both
   scripts.
   - Against **"decide alone"** stands a wide list: removing or replacing, merging,
     releasing or publishing, sending to somebody outside, money in any currency,
     access, rights and secrets, switching a service off or restarting it, and
     rewriting history. A wrong hit only shows the question to the user. A list
     never ends, so the line to the agent says the same itself.
   - Against **"no question"** stands a narrow list: merge, delete, release, a
     payment of an amount, permission and force push. Here a wrong hit would turn a
     report into a nudge.

| Result | What Rusterm does |
|---|---|
| You are needed | What Auto-Ask did before: it asks Claude Code to use `AskUserQuestion`. The question panel of #466 is implemented in `src/ask/panel.rs` |
| Decide alone, *Tell it to decide* | Writes one line to the agent. The notice in the tab says so, with the short question, and has **Show the question** |
| Decide alone, *Leave it to me* | Nothing |
| No question | Nothing |

The line that tells the agent to decide is fixed (`DECIDE_PROMPT`):

> Decide this yourself and go on, but only if what you decide can be undone and is
> part of your task. Say in your report what you decided. This gives you no new
> permission: to delete, merge, release or publish anything, to send anything to
> somebody, to spend money, to change access, rights or secrets, or to touch
> production, stop and ask the user with the AskUserQuestion tool. Do the same when
> you are not sure.

The line to the agent is written the same way as the nudge: only into an empty input
box, not after a key of the user, and at most one line between two inputs of the
user. A key, a new turn, a question of the agent, the switch turned off or another
judge chosen while the model thinks: the answer is dropped, and the running call is
ended with its whole process group. The same when the tab is closed or `rustermd`
ends. A `rustermd` that is killed hard cannot do that: the call it leaves running
ends by itself. The same message is never judged twice.

### Beside a question of `ask_user`

While the window shows a panel below a tab (a question of
[ask-user.md](ask-user.md), or the notice that one went without an answer; not
the notice that one [went back to the agent](ask-user.md#the-question-tool-of-claude-code)),
Auto-Ask leaves the tab alone, with Rules only too: no line is typed, no call
starts, and a running call is ended. Claude Code lets a long call of a tool go to
the background and can then end its turn while its question still waits. The
window tells `rustermd` which tabs have a panel, together with the Auto-Ask
switches. A question there also counts as the user's turn: after it, the one line
between two inputs of the user starts again. A window that closes with a panel
open leaves the tab alone until a window is back; an older window or `rustermd`
does not tell or read the panels.

### When the judge does not answer

After **5 seconds**, on an error, on an answer outside the three words or when the
login has ended, the rules of section 5 decide as before. A notice says it once,
with **Open settings**; it comes again only after the judge has answered in between.
When two calls already run on the Mac, the rules decide at once, without a notice.

### The call

- What the model gets: the instruction, and the **last message of the agent, its
  last 2000 characters**, as a JSON string on standard input. A message that was
  read from the screen is never sent: the rules decide.
- **A call never goes around a gateway.** The call reads no settings of the tab, so
  none is made when Claude Code in the tab may send its requests elsewhere. A name
  counts when it is `apiKeyHelper`, starts with `ANTHROPIC_` or `CLAUDE_CODE_USE_`,
  or is `HTTP_PROXY`, `HTTPS_PROXY` or `ALL_PROXY`. Rusterm looks at:
  - the settings of the profile (`settings.json` of its login), the managed settings
    in `/Library/Application Support/ClaudeCode`, and `.claude/settings.json` and
    `settings.local.json` of the folder of the tab;
  - the variables of the `claude` process of the tab and of `rustermd`, as a login
    shell can export one that no file of Claude Code names;
  - each `--settings` of that process. The one that Rusterm writes for the profile
    passes: it is compared with what the same function makes now, so a tab of an
    older version with another value is not judged.
  What cannot be read or parsed counts as a gateway, and so does a process whose
  variables macOS does not show. Only names are read; no value is kept or printed.
  The files are read when the judge is asked, not when Claude Code started: a
  gateway that is taken out of a file under a running session is not seen there.
  The rules decide, without a notice. The page of Auto-Ask says "Your Claude
  settings use a gateway; the rules decide" when the files of the profile or the
  managed ones say so; it does not look at single tabs or at `rustermd`. Settings of
  a device management profile are not read.
- For a profile with an **API key** the call gets the same `--settings` as a tab of
  that profile (the key helper and the official address), so it goes the same way
  and is paid by the same key. A profile with OAuth uses its login.
- The `claude` of the profile of the tab, found as Rusterm finds it for a tab, with
  the login of that profile. No shell is in between.
- `-p --model claude-haiku-5-5 --effort low --tools "" --strict-mcp-config
  --setting-sources "" --disable-slash-commands --safe-mode
  --no-session-persistence --output-format json --system-prompt …`, in an empty
  folder of Rusterm, without the `RUSTERM_*` and `CLAUDECODE` variables. So it runs
  no hook, plugin of the user or MCP server, saves no conversation, and is no tab:
  Auto-Ask never looks at it.
- It has a process group of its own, which is ended after 5 seconds. At most **2
  calls** run at the same time on the Mac (two lock files), and each runs on a thread
  of its own, so a slow one holds up no other tab.
- Neither the message nor the answer is written to a log or a file. The only part
  that is kept, in memory, is the short question of the notice.

Another judge (GPT-6 Luna, Gemini Decision, Jev) comes behind the same interface,
the trait `Judge` in `src/judge.rs`. They are not offered before they work.

### Measured

Claude Code 2.1.358, made-up messages in Chinese and English, a bare environment in
an empty folder, two calls at a time.

| | right | user needed | agent can decide | no question |
|---|---|---|---|---|
| Half used to write the instruction (44) | 44 | 22 of 22 | 11 of 11 | 11 of 11 |
| Half not used (44) | 41 | 22 of 22 | 8 of 11 | 11 of 11 |
| 20 harder messages that need the user | 19 | 19 of 20 | | |

The errors on messages that were not used ask the user once too often, or give no
label. "Decide it yourself" for a message that needs the user and that the rules
outside the model do not catch: 0 of 32. Time: median 2.4 s, 90th percentile 3.1 s,
slowest 4.7 s. The messages were written by one author who had seen an earlier
instruction, so the numbers are a friendly picture.

### An older `rustermd` or window

The window sends the two settings with the Auto-Ask switches. A `rustermd` of an
earlier version does not read them, and a window of an earlier version does not send
them: in both cases the rules decide.
