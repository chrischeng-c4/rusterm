# Material Design 3 (M3 Expressive) Adoption in Rusterm

Rusterm adopts `weave_surface::desktop` (`weave-surface` with `default-features = false, features = ["desktop"]`) for standard desktop Material Design 3 chrome—settings controls, floating context/sort menus, and inline notice/error banners—while keeping domain-specific terminal and coding-agent views custom-built on `surface` and `surface-app`.

## 1. Dependency & Theme Configuration

Rusterm depends on `weave-surface` with only the `desktop` feature enabled (pulling in zero `surface-material-html`, `weave-view`, or `axum` dependencies), pinned via `[patch]` / workspace coordinates to the exact same `surface` and `weave` revisions used by `weave-desktop` and `surface-material`:

```toml
weave-surface = { git = "https://github.com/chrischeng-c4/weave", rev = "...", default-features = false, features = ["desktop"] }
```

### Desktop MD3 Defaults (`src/dialog.rs`, `DesktopTheme`)

Rusterm's shared Material theme (`dialog::theme()` / `DesktopTheme`) configures Surface's dark palette with Rusterm's color tokens from `src/look.rs` (`PRIMARY`, `DIALOG`, `ON_SURFACE`, `ON_SURFACE_VARIANT`, `OUTLINE`, `SECONDARY_CONTAINER`, `ON_SECONDARY_CONTAINER`, `ERROR`) and enables three desktop MD3 defaults:

| Setting | Value | Desktop Behavior in Rusterm |
|---|---|---|
| **Density** | `Density::Compact` (`-2`) | Applies `-8dp` vertical compactness across MD3 controls (e.g., `32dp` segmented buttons and menu items, compact inline banners) while respecting each family's minimum safe visual height so labels and icons never clip. Individual controls can still override density when needed. |
| **Hit Targets** | `TargetMode::Auto` | On macOS fine pointers (mouse/trackpad), hit boxes hug the compact visual bounds (`28–36px`) so dense settings rows and menu items never cause neighbor mis-clicks; on coarse touch pointers, transparent hit expansion preserves `48×48dp` touch targets. |
| **Motion** | `MotionScheme::Expressive` | Uses M3 Expressive Spatial springs (`Fast 800/0.6`, `Default 380/0.8`, `Slow 200/0.8`) for press corner shape morphing and menu/banner transitions, and Effects springs (`Fast 3800/1.0`, `Default 1600/1.0`, `Slow 800/1.0`) for state layers. Automatically degrades to zero-overshoot fade/instant transitions when macOS Reduce Motion is enabled. |

### Shared Interaction Rules

- **State layers:** Hover `8%`, Focus `10%`, Pressed `10%` (paired with Expressive corner shape morphing), Disabled `38%` ink / `12%` container.
- **Strict `:focus-visible` ring:** `3px` secondary focus ring with `2px` offset renders **only** during keyboard navigation (`Tab` / arrow keys). Clicking a control with the mouse triggers press feedback and corner morphing without leaving a sticky focus outline on release.

### The color of the focus ring

All rings have the Secondary color of the theme (`colors.secondary`, `#38bdf8`), but for the light ones below. Surface gives it to its own components. For the controls that Rusterm draws itself, one function in `src/look.rs` gives it: `look::focusable` makes the node. Without a ring color Surface takes the foreground of a node, which by default is nearly black (#390). The same function shows the ring for the keyboard only, so a press of the mouse leaves none, also in a text field, where the cursor shows the place. The text fields of Surface keep their outline after a press, as Material has it.

The ring of such a control is inside it. On a fill that the Secondary color has less than 3:1 against (the Secondary color itself, the error color), the ring has the light color of text, `ON_SURFACE`. Such a ring is told from what is around the button, not from its fill. `look::focusable` decides this from the fill; no control says it for itself. This is a trade: inside, the light ring has only 1.73:1 against the blue fill and 1.37:1 against the red one. A dark ring has the contrast inside, but none outside, and looks like a smaller button. The outline against the dialog is clear to see, so the light ring stays.

`tests/focus_ring.rs` finds the controls on the screens that it opens, with Tab and the arrow keys, and reads the display list. Each ring needs at least 3:1 against what is painted just outside it, and a ring in the Secondary color also against what is just inside it. It presses the mouse on each control that Rusterm draws, without letting go, and expects no ring until the next key. It does not press the components of Surface; a button of Surface, such as `Browse…`, can show its ring after a press, as before. It also reads the text of `src` for screens that it does not open: it fails for a `Node::new` outside `src/look.rs` unless the role is written there as one that takes no focus, and for a `tab_index` that takes the focus and has a ring. That check does not see what Surface and Weave make for Rusterm, or a node that is made some other way than with `Node::new`. The terminal has no ring: its cursor shows the focus. The sort bar of the list of all tabs is not reached by any key, so the test leaves it out.

---

## 2. Migrated UI Controls

Rusterm replaces three classes of hand-rolled UI controls with `weave_surface::desktop` MD3 components and UX controllers:

### (a) App / Profile / Workspace / Tab Settings Feature Flag Toggles → MD3 Compact `SegmentedButton`

Replaces the hand-rolled `segment_pill`, `feature_flag_row_2`, and `feature_flag_row_3` views in `src/dialog.rs` with `weave_surface::desktop::SegmentedControl` backed by MD3 Compact `SegmentedButton` (`Density::Compact`).

| Settings Dialog | Feature Flag Control | States | Preserved / Synced Node IDs |
|---|---|---|---|
| **App Settings** (`app_settings_dialog`, `⌘,` / sidebar `Settings`) | Global `Feature flags` list (`GlobalFeatureFlags`, e.g. `auto_nudge`) | 2-state: `Off \| On` | `{id_prefix}-segments`, `{id_prefix}-off`, `{id_prefix}-on` |
| **Profile settings** (`profile-dialog`) | Profile overrides of App defaults | Inherit, On, Off | `profile-auto-nudge-{inherit,on,off}` |
| **Workspace Settings** (`workspace_dialog`) | Workspace `Feature flags` list (`FeatureOverrides`, showing inherited Profile value) | 3-state: `Inherit \| On \| Off` | `{id_prefix}-segments`, `{id_prefix}-inherit`, `{id_prefix}-on`, `{id_prefix}-off` |
| **Tab Settings** (`tab_settings_dialog`, Session header / `Auto-Ask` pill) | Tab `Feature flags` list (`FeatureOverrides`, showing inherited Workspace/Profile/App value) | 3-state: `Inherit \| On \| Off` | `{id_prefix}-segments`, `{id_prefix}-inherit`, `{id_prefix}-on`, `{id_prefix}-off` |

See [auto-nudge.md](auto-nudge.md) for the underlying 4-tier `GlobalFeatureFlags` / `FeatureOverrides` resolution and `rustermd` synchronization contract.

**UX upgrades gained from MD3 `SegmentedButton`:**
- **Roving keyboard navigation:** single `Tab` stop per segmented group; `ArrowLeft` / `ArrowRight` / `Home` / `End` move across segments and skip disabled items.
- **`:focus-visible` isolation:** `3px` keyboard focus ring without sticky pointer outlines.
- **M3 Expressive press morphing:** tactile corner-radius shape morph on press and selection transitions.

### (b) 4 Floating Menus → MD3 Anchored & Context `Menu`

Replaces the manual `(left, top)` window clamping and ad-hoc menu lists in `src/view.rs` with `weave_surface::desktop`'s `MenuState` / `ContextMenuState` (powered by `surface-material`'s `CommandMenuMeasurement` and `place_menu`):

| Menu | Source Function & Container ID | Trigger | Items / Structure |
|---|---|---|---|
| **Tab right-click context menu** | `tab_context_menu` (`#tab-context-menu`) | Secondary click on a tab in the tab strip | `Pin tab` / `Unpin tab` (`#tab-menu-pin`), `Move left` (`#tab-menu-move-left`), `Move right` (`#tab-menu-move-right`), `Close tab` (`#tab-menu-close`, unpinned only) |
| **Workspace right-click context menu** | `workspace_context_menu` (`#workspace-menu`) | Secondary click on a workspace row in the sidebar | `Pin workspace` / `Unpin workspace` (`#workspace-menu-pin`), `Workspace settings` (`#workspace-menu-settings`), `Move up` (`#workspace-menu-move-up`), `Move down` (`#workspace-menu-move-down`), `Close workspace` (`#workspace-menu-close`, unpinned only) |
| **Workspace sort menu** | `workspace_sort_menu` (`#workspace-sort-menu`) | Sort button in the workspace sidebar header | `SortOrder::ALL` entries (`#workspace-sort-*`) with active checkmark indicator |
| **Tab list actions & sort menu** | `tab_list` (`#tab-list`) | Tab count button in the tab bar | Compact sort header (`#tab-sort-bar`), scrollable tab rows (`#tab-list-rows`), and conditional reopen-closed-tab footer when `closed_tabs` is non-empty |

**UX upgrades gained from MD3 Anchored / Context `Menu`:**
- **Automatic viewport edge flip:** `place_menu` flips `Below ↔ Above` and `Trailing ↔ Leading` and clamps within safe window insets whenever a menu opens near the bottom or right window edge (eliminating manual `clamp` math and off-screen clipping).
- **Keyboard roving navigation:** `ArrowUp` / `ArrowDown` / `Home` / `End` cycle through enabled items and automatically skip disabled boundary actions (`Move up` / `Move down` / `Move left` / `Move right`).
- **500ms Typeahead prefix jump:** typing characters while a menu is open jumps focus to the first enabled item matching the buffered prefix.
- **One line for each entry:** a menu is wide enough for its longest entry, with its symbols, in the fonts of the app. The workspace menu is `228px` wide: `Unpin workspace` with a symbol and a checkmark needs `225px`. Since Surface v0.22.0 a menu that opens at a point is as high as its rows, so an entry that takes two lines cuts nothing off (#141, #382). A menu is at most as high as the window less `8px` at the top and at the bottom; in a lower window it scrolls and its scrollbar stays visible. Since Surface v0.23.0 the focus ring of a row ends beside that scrollbar.
- **One color:** every menu has the Surface Container color of the theme, which is `SURFACE_HIGH`, also the menu of the profiles and the list of all tabs (#388).
- **Space at the sides:** since Surface v0.23.0 the content of a menu that opens at a point reaches both sides. The rows and the line of the profile menu do so, as in the design. The design has a space at the sides of the list of all tabs, so `tab_list` adds its own, `4px` as above and below.
- **`Escape` & dismissal focus restoration:** closing a menu via `Escape`, outside click, or item activation restores focus to the invoking trigger (or returns focus cleanly to the active terminal) and isolates `Escape` so inner menus do not dismiss parent dialogs.

### (c) Auto-Ask Notice Strip & Inline Error / Shell Banners → MD3 Compact `Banner`

Replaces the hand-rolled `auto_nudge_strip` and `notice` bars in `src/view.rs` with `weave_surface::desktop::BannerView` backed by MD3 Compact `Banner` (`Density::Compact`):

| Banner | Source Function & ID | Severity / Role | Content & Actions |
|---|---|---|---|
| **Auto-Ask notice strip** | `auto_nudge_strip` (`#auto-nudge-strip`) | Info / Accent (`Bolt` icon) | `Auto-nudged → AskUserQuestion ({secs:.1}s) · anti-loop 1/1` (inline banner text in `src/judge_view.rs`; no separate `#auto-nudge-antiloop` node) + dismiss `×` (`#auto-nudge-dismiss`) |
| **Shell fallback warning** | `notice` (`#shell-fallback`) | Warning (`Warning` icon) | Missing `rush` fallback shell notice + dismiss (`#shell-fallback-dismiss`) |
| **Shell exit banner** | `notice` (`#shell-exit`) | Info (exit `0`) / Error (non-zero or signal) | Exit code / signal message + `Start again` action (`#start-again`) + dismiss (`#shell-exit-dismiss`) |
| **Agent OSC 7501 error banner** | `notice` (`#agent-error`) | Error (`Error` icon) | `Agent reported error via OSC 7501 · Included in ⌘J attention cycle` |

**UX upgrades gained from MD3 Compact `Banner`:**
- Consistent MD3 severity color roles, leading icon alignment, multi-line text wrap, 1–2 action slots, and Expressive Spatial expand/collapse transitions.
- Dismiss actions return focus cleanly to the terminal input without trapping keyboard focus on a removed node.

---

## 3. Explicit Architectural Boundary (Domain Views Kept Custom)

`surface` is a pure Material Design 3 library and `weave-surface` is a general MD3 bridge. Rusterm intentionally keeps terminal- and coding-agent-specific widgets as custom `surface` / `surface-app` views rather than pushing terminal domain concepts into `surface-material`:

| Custom Rusterm Widget | Location & Spec | Why It Stays Custom |
|---|---|---|
| **Terminal `CellGrid` & `terminal-screen` / `terminal-input` overlay** | `src/live.rs`, `src/cells.rs`, [terminal-input-and-rendering.md](terminal-input-and-rendering.md) | Requires zero-slop raw pointer capture, `ClickOrSelect` heuristics for Claude Code / `?1000h`, `⌘+Click` logical-line link detection, Kitty CSI-u / IME cursor positioning, and `zerowidth()` grapheme/emoji shaping. |
| **Floating `! <cmd>` Run (`▷`) / Copy (`❐`) overlay** | `Live::bang_overlay_view` (`src/live.rs`) | Anchored directly to live PTY viewport row coordinates above `terminal-screen` with cursor-line exclusion and bash-mode dispatch timing. |
| **Rush Telemetry panel** | `src/telemetry_view.rs`, [system-metrics.md](system-metrics.md) | Real-time CPU, memory, process tree, and PTY metrics charts driven by `sys_metrics` snapshots. |
| **Agent-status Tab Strip & Workspace Sidebar rows** | `tab_strip`, `pinned_tab_strip`, `workspace_row` (`src/view.rs`, `src/strip.rs`) | Dense pin-zone dividers, live agent status glyphs (`Running` / `Waiting` / `Done` / `Failed`), unread badges, and drag/reorder semantics specific to multi-agent terminal sessions. The contents of the sidebar are always 240 px wide: a workspace or profile name that has no room is cut with an ellipsis, and the icons and numbers of the states are always complete (`tests/sidebar_layout.rs`). |
| **Shortcut keycap bar** | `src/view.rs` | Monospace macOS modifier keycap hints (`⌘,`, `⌘J`, `⌘K`, etc.) integrated with Rusterm's keyboard-first terminal workflow. |

---

## 4. Verification & Design References

- **Automated checks:** Rusterm's unit and UI integration test suite (`cargo test`), strict `clippy --all-targets -- -D warnings`, and release `Rusterm.app` bundle (`./scripts/bundle-app.sh`) verify settings segment toggles, menu open/flip/typeahead/dismissal, and banner rendering & dismissal.
- [Profile switcher, Claude setup and workspace overflow](../design/profiles.md) documents the local changes to these screens.
- **Historical design references (active UI design now lives in Folio project `Rusterm Design`):** Claude Design canvas **Rusterm Design** (https://claude.ai/artifact/1hWafRMdBVZFFcFcoskNNy) — Settings Dialogs (MD3 Expressive Compact Segmented Buttons), Context & Sort Menus (MD3 Anchored Menu with Typeahead/Checkmarks), and Auto-Ask MD3 Compact Banner (`design/`). The screens were ported from the Stitch project `projects/1243902359836146073`, which is a reference only:
  - **Hangar — MD3 Expressive Compact (Density -2) Adoption via `weave_surface::desktop`**:
    - Artboard: https://claude.ai/artifact/1hWafRMdBVZFFcFcoskNNy#artboard-Explorations-MD3-adoption
    - Ported from Stitch screen: `0614cfee88954463b3c10eca5e6eabaf` (`projects/1243902359836146073/screens/0614cfee88954463b3c10eca5e6eabaf`)
    - HTML resource: `projects/1243902359836146073/files/b221a94cce4f4ab498dd90257f070bd2` ([md3-expressive-adoption.html](../design/md3-expressive-adoption.html))
    - PNG resource: `projects/1243902359836146073/files/6fc7a971f00b480cb6175fd007b4ea99` ([md3-expressive-adoption.png](../design/md3-expressive-adoption.png))
