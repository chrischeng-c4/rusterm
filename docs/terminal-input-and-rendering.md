# Rusterm Terminal Input, Selection, and Font Rendering

This document details the low-level terminal interaction semantics (`src/live.rs`, `src/input.rs`, `src/links.rs`) and macOS font/emoji rendering pipeline (`src/look.rs`, `src/terminal/screen.rs`, `src/cells.rs`).

## 1. Mouse & Selection Semantics

Rusterm renders a transparent `terminal-screen` overlay (`Role::Group`, `tab_index(0)`) above the `CellGrid` and `terminal-input` nodes, handling raw pointer events directly via Surface's `View::on_pointer_input`.

### Zero-Slop Raw Pointer Capture (`accepts_pointer_input` / `pointer_input`)

- **Immediate `Down` capture (0px slop)**: primary button `Down` is captured immediately on `terminal-screen` rather than waiting for Surface's default drag threshold. Middle/secondary buttons are captured when TUI mouse reporting is active (`mouse_mode != MouseMode::None`) and not bypassed.
- **`⌘+Click` link precedence**: holding `Command` (`Modifiers.meta`) on primary `Down` runs `links::detect_shown_at` on the frame drawn in the window (joining `WRAPLINE`-wrapped rows) before TUI mouse reporting. Releasing within `6.0 px` of `origin` acts on what was under the pointer on `Down`, also when the output changed in between. A plain click never opens a link. It opens:
  - `http://` / `https://` URLs (trimming trailing sentence punctuation while keeping balanced `()` / `[]`) via non-blocking `/usr/bin/open` (reaped on a background thread). An address ends where the rules below say, so the address that opens is the drawn text up to that point:
    - **Punctuation always ends an address**: CJK symbols and punctuation (U+3001–U+3004, U+3008–U+3020, U+30FB, U+3030, U+303D–U+303F), the em dash (U+2014), quotes (U+2018–U+201F), the ellipsis (U+2026) and full-width punctuation (U+FF01–U+FF0F, U+FF1A–U+FF20, U+FF3B–U+FF40, U+FF5B–U+FF65). Ideographic space (U+3000) ends it as whitespace already. `々 〆 〇 ー` are letters, not punctuation.
    - **CJK letters** (Han, kana, Hangul, bopomofo, halfwidth kana) and **full-width letters and digits** (U+FF10–U+FF19, U+FF21–U+FF3A, U+FF41–U+FF5A) count as CJK text. In a path or query, CJK text ends an address when it directly follows an ASCII letter or digit (`https://example.com/x請看` opens `https://example.com/x`). Otherwise it belongs to the address.
    - **In the host** (before the first `/`, `?` or `#`) a cut is made only when the host before it is complete: a name with a dot whose last label is two or more ASCII letters, or `localhost`, or an IPv4 address, each with an optional port. So `https://example.com請看` opens `https://example.com`, and `https://localhost:3000請看` opens `https://localhost:3000`. A host without a dot (`https://x中.example/`, `https://good。evil.com`) opens nothing, because a cut there could reach another host. A full-width letter or digit in a host opens nothing. The full stops and separators U+3002, U+FF0E, U+FF61, U+FF0F, U+FF1A and U+FF20 cut a host like the ASCII ones do, but only when the text after the cut opens no host. That text runs on through these separators up to the next blank, control character, `<`, `>`, `"`, `` ` `` or other punctuation. The cut opens nothing when, in that text, (1) there is an ASCII `.`, `/`, `:` or `@`; (2) there is a full-width letter or digit, a soft hyphen, a zero-width or combining character, a variation selector or a `%`; or (3) a separator, the cut one included, is followed by anything other than CJK text, the end of the text, a blank, `<`, `>`, `"`, `` ` `` or other punctuation, or another separator (which is checked the same way). So `https://evil.com。google.com`, `https://good.com。evil。com`, `https://good.com。evil．com/x`, `https://good.com．．evil.com`, `https://good.com。ｅvil。ｃｏｍ`, `https://example.com。１２３`, `https://example.com。%65vil`, `https://example.com。-evil`, `https://example.com。_evil`, `https://example.com。~evil` and `https://example.com。évil` open nothing. A `＠` (U+FF20) that cuts a host always opens nothing (`https://google.com＠evil.com/x`, `https://good.com＠evil。com`). Full stops followed by CJK text, or by a closing punctuation mark, do open: `https://example.com。謝謝`, `https://example.com。請看。謝謝`, `https://example.com：請看` and `https://example.com。」evil.com` each open `https://example.com`. Known limits, accepted: `https://example.com。API 文件` and `https://example.com。évil` open nothing, because the text reads as another host; `https://example.com。公司` opens `https://example.com`, because CJK text after a full stop is read as sentence text. U+FE52, U+FE6B and U+2024 in a host open nothing. A cut at CJK text in a host also opens nothing when the text after the cut, up to the next blank or punctuation, contains `.`, `/`, `:` or `@` (`https://example.com請看.tw`, `https://example.com請看@evil.example`), because the address may go on longer.
    - **A closing bracket with no opening one** (`)`, `]`, `}`) before CJK text ends the address before it: `[文](https://example.com/x)請看` and `(https://example.com/x)請看` open `https://example.com/x`. A balanced pair belongs to the address (`…/wiki/A_(B)`). A cut made by this rule is checked in the host the same way as any other cut there, so it never relaxes the host check.
    - **Otherwise CJK text belongs to the address**: after `/`, `?`, `&`, `=`, `#`, `-`, `_`, `.`, or after other CJK text. So `https://zh.wikipedia.org/wiki/中文` and `…/wiki/Python_語言` open whole, as does `%E4%B8%AD`.
    - **Trailing `*`, and a `%` at the very end**, are not part of the address. So is a `%` right before CJK text (`https://example.com/x%請看` opens `https://example.com/x`). A `%` followed by an ASCII letter or digit stays, as on `main`: `https://example.com/x%2`, `https://example.com/users/%d` and `https://example.com/a%b` open whole. `%E4%B8%AD` stays whole.
    - **Cost**: the address is read in one pass from its start up to the click, so a line with many addresses costs in proportion to its length.
    - **Known cost**: `https://zh.wikipedia.org/wiki/C語言` opens `https://zh.wikipedia.org/wiki/C`. It looks the same as a sentence after the address. Browsers copy such addresses percent-encoded, and those open whole. An OSC 8 link whose text and destination are both `https://zh.wikipedia.org/wiki/C語言` opens the whole address, which differs from the same address printed as plain text.
    - **Bracket after `/`**: `https://example.com/「x」` opens `https://example.com/`, because the bracket ends the address and the site the user sees is the one that opens.
    - **Cut on a wrapped row**: a cut may fall on the first column of a row that the terminal wrapped. The address is read from the joined row, so it opens the same as on one row.
    - **OSC 8 links** follow the same rules for the text around them. A link opens when its text is its destination and that destination is not itself ended by punctuation (`https://example.com/x。` as destination opens nothing).
    - **Highlight**: nothing is highlighted today (#117 waits for Surface). When #117 comes, the highlight must mark exactly the part that opens.

    | # | Drawn text | Opens |
    |---|---|---|
    | 1 | 請看 https://example.com/x。 | https://example.com/x |
    | 2 | 請看https://example.com/x。 | https://example.com/x |
    | 3 | https://example.com/x請看 | https://example.com/x |
    | 4 | https://example.com請看 | https://example.com |
    | 5 | https://example.com/x，請看 | https://example.com/x |
    | 6 | （https://example.com/x） | https://example.com/x |
    | 7 | https://example.com/x* | https://example.com/x |
    | 8 | https://example.com/x% | https://example.com/x |
    | 9 | https://example.com/%E4%B8%AD | whole |
    | 10 | https://zh.wikipedia.org/wiki/中文 | whole |
    | 11 | https://zh.wikipedia.org/wiki/Python_語言 | whole |
    | 12 | https://example.com/?q=中文 | whole |
    | 13 | https://example.com/%E4%B8%AD文 | https://example.com/%E4%B8%AD |
    | 14 | https://example.com/a.b。 | https://example.com/a.b |
    | 15 | https://example.com/x。請看 | https://example.com/x |
    | 16 | https://zh.wikipedia.org/wiki/中文請看 | whole (the same as a sentence, see the known cost) |
    | 17 | https://example.com/「x」 | https://example.com/ |
    | 18 | https://x中.example/ | nothing |
    | 19 | 請看https://x中.example/ | nothing |
    | 20 | OSC 8: text and destination https://example.com/x, then 請看 | https://example.com/x |
    | 21 | OSC 8: text and destination https://example.com/x, then 。 | https://example.com/x |
    | 22 | OSC 8: text and destination https://example.com/x。 | nothing |
    | 23 | https://localhost:3000請看 | https://localhost:3000 |
    | 24 | https://example.com請看.tw | nothing |
    | 25 | https://example.com請看@evil.example | nothing |
    | 26 | https://good。evil.com | nothing |
    | 27 | https://zh.wikipedia.org/wiki/C語言 | https://zh.wikipedia.org/wiki/C |
    | 28 | https://example.com。 | https://example.com |
    | 29 | https://example.com/x%2 | https://example.com/x%2 (whole; changed in round 2, see the rule on `%`) |
    | 30 | https://ｅxample.com/ | nothing |
    | 31 | https://example.com/ｘ | https://example.com/ｘ |
    | 32 | https://evil.com。google.com | nothing |
    | 33 | https://google.com＠evil.com/x | nothing |
    | 34 | https://example.com。謝謝 | https://example.com |
    | 35 | https://example.com，請看 | https://example.com |
    | 36 | https://evil﹒com | nothing (U+FE52) |
    | 37 | https://evil․com | nothing (U+2024) |
    | 38 | https://evil﹫com | nothing (U+FE6B) |
    | 39 | [文](https://example.com/x)請看 | https://example.com/x |
    | 40 | (https://example.com/x)請看 | https://example.com/x |
    | 41 | https://zh.wikipedia.org/wiki/A_(B)中文 | whole |
    | 42 | https://example.com/x%請看 | https://example.com/x |
    | 43 | https://example.com/x』 | https://example.com/x |
    | 44 | https://example.com/x】 | https://example.com/x |
    | 45 | https://example.com/x； | https://example.com/x |
    | 46 | https://example.com/x！ | https://example.com/x |
    | 47 | https://example.com/x？ | https://example.com/x |
    | 48 | https://example.com/x： | https://example.com/x |
    | 49 | https://example.com/x。 | https://example.com/x |
    | 50 | https://good.com。evil。com | nothing |
    | 51 | https://good.com。evil．com/x | nothing |
    | 52 | https://good.com．．evil.com | nothing |
    | 53 | https://good.com＠evil。com | nothing |
    | 54 | https://example.com＠請看 | nothing |
    | 55 | https://example.com。請看。謝謝 | https://example.com |
    | 56 | https://example.com。支援API。謝謝 | https://example.com |
    | 57 | https://example.com：請看 | https://example.com |
    | 58 | https://example.com/users/%d | whole |
    | 59 | https://example.com/a%b | whole |
    | 60 | https://good.com。ｅvil。ｃｏｍ | nothing |
    | 61 | https://example.com。１２３ | nothing |
    | 62 | https://example.com。%65vil | nothing |
    | 63 | https://example.com。-evil | nothing |
    | 64 | https://example.com。_evil | nothing |
    | 65 | https://example.com。~evil | nothing |
    | 66 | https://example.com。`U+00AD`evil (soft hyphen) | nothing |
    | 67 | https://example.com。`U+200B`evil (zero-width space) | nothing |
    | 68 | https://example.com。`U+0301`evil (combining acute accent) | nothing |
    | 69 | https://example.com。」evil.com | https://example.com |
    | 70 | https://example.com。公司 | https://example.com (accepted limit) |
    | 71 | https://example.com。API 文件 | nothing (known limit) |
    | 72 | https://example.com。évil | nothing (known limit) |

    Each row has a test in `src/links.rs` (`row_01_…` to `row_72_…`, the OSC rows in the terminal tests). Row 29 changed in round 2 of issue #129: a `%` followed by an ASCII letter or digit is kept, as on `main`, and the first version cut it. Rows 58 and 59 are the same case. Rows 60 to 72 were added in round 3: after a full stop, only CJK text, a closing punctuation mark or the end may follow; any other character opens nothing. A test also checks every full stop and separator with every visible ASCII character and every full-width character from U+FF01 to U+FF5E as the next one. A test checks that a line of 30,000 addresses is read in one pass, and another that a line of 80,000 `(a)中` after one address is read in one pass too. The decision is in issue #129.
  - Existing file paths (`path`, `path:line`, `path:line:col`, `file://`, or `KEY=path`, resolved relative to the live tab's `cwd`) via `/usr/bin/open`, or only revealed in Finder when opening could run something (see "⌘+Click on a file").
  - Claude Code `! <cmd>` blocks (the same blocks that have Run buttons: the whole command is in view), unwrapping and pasting them directly into the active terminal.
  - An address that the program broke over two rows itself (not a `WRAPLINE` wrap) is not opened, because the first row is only a part of it. The sign: the address ends its row within 4 columns of the right edge, and the next row is indented and goes on with one of `/ ? & = % #`. A broken address without these signs cannot be told apart from a whole one.
  - **OSC 8 links** (a program names the destination itself). ⌘+Click on one opens it only when the text of the link *is* the destination, character for character: the link's own row, or its rows joined. There is no normalizing. Rows are joined only across a broken line: a wrap of the terminal, or a row that ends within 4 columns of the right edge above an indented one. Parts on one row are never joined. The same address listed on lines of its own opens from each. It is not opened when what stands right against it reads as more of the address (text before or after it, also after a wrap, or an indented next row that goes on like an address), when its text has the color of its background, or when it goes on below the view. The link is the one on the screen as drawn, not one written since. Only `http` and `https` are opened, and nothing with control, space, invisible or direction-changing characters. A link that is not opened does not fall back to the address found in the text, because that is not where the link goes. All this is for a link that opens without its destination being shown. One with any other text goes by the rules of "The destination of an OSC 8 link".
  - **Opening failed**: when the program that opens does not start, or ends with a code other than 0, a bar at the bottom of the terminal says "Could not open the link" (or "the file") with the address or path, offers to copy it, and closes after 8 s or on dismiss. It does not take the keyboard. The program is `/usr/bin/open`; `RUSTERM_OPEN_PROGRAM` replaces it, which the tests use. It runs on a thread of its own, so the window never waits for it. Design: artboard "Terminal-links" in "Rusterm Design".
- **⌘ held over a link** (#117, design: artboard "Terminal-links", panels 2 and 6): the whole link is underlined, on every wrapped row that is in view, and the pointer is a hand.
  - **What is underlined** is what ⌘+Click opens: an address, a file path that exists (with its `:line:col`), or an OSC 8 link that a click opens, at once or after its destination was shown. Both use the same function, `links::link_at`, on the drawn frame, so they cannot disagree. A `! <cmd>` block is not underlined, although ⌘+Click types it: it has its buttons. Text without a link, an address that the program broke, and an OSC 8 link that a click refuses keep the text cursor and get no underline. The line has the color of the text and lies where the underline of a program lies. Both halves of a wide character get it.
  - **When it changes**: `View::on_modifiers_change` of Surface says that ⌘ went down or up under a still pointer, that the pointer left the terminal, and that the window lost the focus. ⌘ that is already down when the pointer enters comes with the first move. A new screen, a scroll and a new font size look again at the same place in the terminal. Nothing polls the keyboard.
  - **When it is forgotten**: Surface does not say that ⌘ went up when the terminal is not in the view, and not after a new size of the window, because it does not know where the pointer is until it moves. So the hold ends when the tab is hidden, when the telemetry panel or the report after a restart takes the place of the terminal, when a dialog or a menu opens, and when the window gets another size. ⌘ that stayed down counts again with the next move or the next change of a modifier key.
  - **Known limit**: Surface makes no call for a node that appears under a still pointer. After a change of tab by key with ⌘ still down, the new tab underlines with the first move or the next change of a modifier key. It makes none either when the terminal itself moves in the window under a still pointer (the bar of ⌘F, a banner): the underline then keeps the old place in the terminal until the pointer moves or a modifier key changes.
  - **While a button is down** for a selection or for the program there is no underline, because the press already has another meaning. The same goes for a ⌘+Click that was dragged away: its release opens nothing, so nothing is underlined until the button is up. A program that uses the mouse itself changes nothing: ⌘+Click has precedence there, so its links are underlined too, and it gets the same reports of the pointer as before.
  - **An old screen** (`is_current()` is false: the tab was just shown and its current screen is not there yet) gets no underline, because a click on it opens nothing.
  - **Cost**: without ⌘, a move of the pointer does nothing. With it, the frame is read again only when the pointer is over another cell. It asks `rustermd` for nothing: the frame that is drawn holds all that is needed.
  - **Whether a file exists** is asked on a thread of its own (`src/link_files.rs`), never on the thread of the window, because a disk can be slow and a network volume can hang. The window draws without an underline until the answer wakes it. One answer is kept, for the path under the pointer: moving along the path asks nothing. A new screen asks again, and the last answer stays until the new one is there. Another path, or a new press of ⌘, starts without an answer. Each tab has at most one such thread. While it is busy only the newest question waits, and it ends when none is left. ⌘+Click itself still looks at the disk once, when the button goes down.
- **The destination of an OSC 8 link** (#116, design: artboard "Terminal-links", panel 3): when the text of the link is not the address, the destination is shown while ⌘ is held over it, and ⌘+Click opens it.
  - **Shown is opened**: `links::destination` makes one string from the run of the drawn frame. The box draws that string and the click opens the same one. It is not read again, not from the terminal and not from a newer frame.
  - **Only what was shown opens**: a press opens such a link only when the last view had the box with this destination, and had it for at least 300 ms. A program can change the link right before the button goes down, and then the new destination was not read. An earlier press opens nothing and lets the box appear or stay; the next one opens it. No such press goes to the program or starts a selection. A press on a refused link does, as on any text, and so does one on a file whose box is not there: whether the file exists is not known then, and the thread of the window does not ask the disk for it. For a file whose box was read it asks once, as for a path in the text.
  - **An address** is `http://` or `https://` and has visible ASCII characters only. In the path, the query and the fragment any other character, and `" < > ^ { | }` and the backtick, is percent-encoded, and is shown and opened that way. So an invisible or direction-changing character there is seen as `%E2%80%8B`.
  - **A file** is `file://` with no host or `localhost`. The path is decoded, and the decoded path is shown and opened. It has to exist, which is asked in the same way as for a path in the text. It opens in the same way too ("⌘+Click on a file"): what could run is only revealed in Finder, whatever the text of the link says. The program that opens runs in `/`, because `open` takes an address for a file when its folder has one of that name.
  - **Refused**, with no underline, no box and nothing opened: another scheme; a host with a character other than an ASCII letter, a digit or `. - _ : [ ]` (so no look-alike letters, no invisible or right-to-left characters, no `%`); a user name (`https://good.example@evil.example`); a backslash, a space or a control character; a file on another host; a path that is not absolute, is not UTF-8 after decoding, has a control, invisible or direction-changing character or a blank other than a space, or ends with a space; a path with a letter that is written from right to left, because the box would show its parts in another order; a path in `/net/`, `/Network/` or `/home/`, because only looking at it can ask a server, also in other case, through `/System/Volumes/Data` or `/Volumes/<name>` (any volume, because none is looked at), and one with `..`, which can lead there too; a `?` or `#` in a file address that is not encoded; a link over a limit (its address is empty); a link whose text has the color of its background, or half a wide character. It never falls back to the text.
  - **Not recognised**: look-alikes within ASCII (`l` and `I`). An `xn--` host is shown as it is. A path can have look-alike letters of other scripts.
  - **The box** lies 10 px below the last row of the link, at the left edge of the text, or above its first row when there is no room below. It is at most 520 px wide, and as wide as the terminal when it does not fit otherwise. The destination is wrapped at any character and is never cut off. The box has a whole number of pixels, one more than its longest line needs, because a line that gets less is painted as two. A character that is not ASCII gets the room of two, because it can come from a wider font. When all of it does not fit, the link is refused. The box takes no pointer input, and it is drawn over the Run buttons and the bar of a failed opening, so that nothing hides a part of it.
  - **The rows of one link** are found as before: the row under the pointer, and those that go on over a broken line. All of them are underlined.
  - **Claude Code** (tried on 2026-12-24 with 2.1.358, a made-up home and a stand-in for the API): without `FORCE_HYPERLINK` it writes `text (address)`, and only the address is a link, with itself as its text. With `FORCE_HYPERLINK=1` it writes only the text, and `file://` links too. Rusterm does not set it. That is for the user to decide.
- **How links reach the window**: a `Snapshot` carries `links`, one run for each row of a linked stretch in view (row, first and last column, address). `rustermd` serializes the snapshot, so it needs no new request. The wire protocol stays at version 2: the field is new and optional. A daemon that does not send it means no links, and a client that does not know it ignores it. At most 256 runs of one screen carry an address, and an address has at most 2048 bytes; a run over either limit has an empty address and is not opened.
- **One frame, one reader**: Run, Terminal, Copy, ⌘+Click and links turn cells into text with the same function (`links::drawn_lines`) on the frame that was drawn. A newer frame only decides whether to send: the rows, `history` and `scroll_offset` must still be the same. It never supplies text.
- **Past the edges of the view**: a `Snapshot` holds up to 64 rows of a line that wraps out of the view (`above`, `below`), so what goes on past the view is read from the same frame. An address opens only when the view shows it from its scheme through its whole host, user name and port included, with the character that ends the host (`/`, `?`, `#`, a blank or the end of the line). One that starts above the view is never opened, and neither is its visible end as an address of its own. A path further on may be below the view: the address then opens whole, up to 64 rows. A file path opens only when all of it is in view. A link of a program's own goes by the same rules, and its whole text has to be in view. A refused click does nothing and shows no message. A `! <cmd>` block is taken only when its first line starts in view. Double and triple click use `logical_line`: in a tab of `rustermd` it rebuilds the line from the shown snapshot and reads rows outside the view with `text_between`, up to 512 rows.
- **Half a wide character**: when a program deletes or overwrites one half, the picture no longer says what the cells hold. Such a line has no Run button and opens nothing; Copy writes a blank for the missing part.
- **`ClickOrSelect` (Claude Code & `?1000h` Click Mode)**:
  - When `OSC 7501` reports `app == "claude-code"` OR the terminal is in DEC `?1000h` (`MouseMode::Click`), single primary `Down` enters `PointerGesture::ClickOrSelect` instead of immediately sending a press to the PTY.
  - **Drag**: moving to another cell or more than `3.0 px` promotes the gesture into a local `SelectionMode::Char` drag (`update_selection_move`) so users can drag-select text naturally inside Claude Code without fighting TUI mouse reporting.
  - **Single click**: releasing without dragging emits SGR/X10 `Press` + `Release` at `(col, row)` so clicking buttons/links inside the TUI still works.
  - **Double/triple click**: `click_count == 2` / `>= 3` falls straight through to local word / logical-line selection.
- **`Option` (`Alt`) / `Shift` bypass for `?1002h` / `?1003h` TUIs**:
  - In `MouseMode::Drag` (`?1002h`) or `MouseMode::Motion` (`?1003h`), pointer events are forwarded directly as SGR (`\x1b[<cb;cx;cyM/m`) or X10 (`\x1b[M...`) packets.
  - Holding `Option` (`Alt`) or `Shift` bypasses TUI mouse reporting so primary clicks/drags perform local selection (and `Option` + wheel scrolls local scrollback).
- **`?1003h` hover deduplication**:
  - `shown.last_hover_cell` tracks the last `(col, row)` sent for no-button motion (`MouseMode::Motion`); `accepts_pointer_input` and `pointer_move` skip redundant hover events while the pointer stays within the same cell.
- **Scrollback & `?1007h` alternate-screen scroll**:
  - Trackpad/wheel pixels accumulate in `shown.wheel` and convert into whole-line steps (`cell.height`).
  - Priority order (`scroll_input`):
    1. If `mouse_mode != None` and `Alt` is not held: sends SGR/X10 `WheelUp` / `WheelDown` packets (capped at 32 per event).
    2. Else if `alternate_screen && alternate_scroll` (`?1007h`) and `Alt` is not held: emits repeated `\x1bOA`/`\x1b[A` or `\x1bOB`/`\x1b[B` (`encode_alternate_scroll`, capped at 200).
    3. Otherwise scrolls Rusterm's local scrollback history.
- **A view that is scrolled up stays on its lines** while the program prints. A line that goes into the history moves the view up by one. When only a part of the screen below its top row scrolls, no line goes there, and the view stays where it is. `alacritty_terminal` 0.26 moves it up in both cases, in the end past the oldest line. So `Screen::output` puts it back in the same locked step as the output: it knows the row at the top of the view by the address of its cells and by what they hold, and looks where that row is now. When it has left the history, the oldest lines are shown. One case is left: a part of the screen scrolls, the program changes to the other screen in the same piece of output, and the size changes before it comes back. The view is then too far up by the lines that scrolled, and at most at the oldest line. This runs where the terminal lives, for most tabs in `rustermd`.
- **Edge auto-scroll**:
  - Dragging local selection above `bounds.y` or below `bounds.y + bounds.height` scrolls proportionally to overshoot (`((overshoot / cell_height).ceil() as i32).clamp(1, 5)` lines per move event) and extends selection continuously into scrollback.

### Find (`⌘F`) and Clear (`⌘K`)

A tab that the window runs and a tab of `rustermd` behave the same.

- **Where a search runs**: with the scrollback, so in a tab of `rustermd` it runs in the daemon (`search`). Both use the same function, so wide characters, wrapped lines and scrollback give the same matches.
- **Limits**: a search keeps the newest 1000 matches, so the count stops at 1000. A query of more than 1000 characters matches nothing. The scrollback itself has at most 100,000 lines (10,000 by default).
- **The window does not wait**: in a tab of `rustermd` a search has a thread and a connection of its own, so keys, output and drawing go on over the other connection. At most one search of a tab is on its way. A newer query replaces one that is still waiting, and the answer for an older query is dropped. Until the answer arrives, the count of the query before it stays. The screen of the daemon is locked while it searches, so a picture of that tab can wait for as long as one search takes.
- **While the tab prints**: an open search runs again so that new lines are found. A new query is searched at once. The same query starts again at most every 200 ms, and never sooner than three times what the last search took, so a long scrollback leaves at least two thirds of the time to the program. One search of a query is on its way at a time, and the last change of the screen is always searched.
- **A highlight is drawn only on text that matches**: a position counts from the oldest kept line, so when the scrollback is full, new output moves the text under the matches of the last search. Each highlight is checked against the cells that are shown, and one that does not fit is left out until the next search.
- **Next and Previous** find the match again and scroll to it in one step, under the lock of the screen (`scroll_to_match`). The match is looked for where it was and then in older lines, where new output can only have moved it. When it is gone, the view stays.
- **A search that fails or gets no answer in time** shows no match for a new query and keeps the last result for the same one. Rusterm writes one line to its log for each connection.
- **Clear**: removes the scrollback (`clear_scrollback`) and keeps the running program. The selection and the matches are dropped, and an open search runs again on what is left.
- **A `rustermd` that does not know these requests** (`search`, `scroll_to_match`, `clear_scrollback`) answers `invalid request`. Find then shows no match, Clear changes nothing, and Rusterm writes one line to its log for each connection. There is no message in the window: no released `rustermd` lacks them.
- **Why the protocol version stays 2**: these requests were added before protocol 2 was released in 0.7.0, so they are part of protocol 2. Any new request after 0.7.0 needs either a higher version or this kind of detection.
- **Every transport implements every function**: `SessionTransport` has no default methods, so a missing one is a build error. An empty default is what made Find and Clear do nothing.

## 2. Keyboard, IME & Claude Code `!` Smart Paste

### Key Encoding (`src/input.rs`)

- **`Shift+Enter`**: always emits Kitty CSI-u `\x1b[13;2u` so modern CLI agents (`claude`, `codex`) and `rush` insert a literal newline instead of submitting prematurely.
- **Kitty keyboard protocol (`DISAMBIGUATE_ESC_CODES`)**: when `snapshot.kitty_keyboard` is active, encodes modified `Enter` (`\x1b[13;{p}u`), `Backspace` (`\x1b[127;{p}u`), `Tab` (`\x1b[9;{p}u`), `Escape` (`\x1b[27u` / `\x1b[27;{p}u`), `Ctrl+Space` (`\x1b[32;{p}u`), and `Ctrl+<key>` (`\x1b[{code};{p}u`).
- **`Option` (`Alt`) keys**:
  - Printable `Option+<key>` is left to the macOS keyboard layout (`encode_with_modes` returns `None` so `on_input` commits the layout character).
  - `Option+Left` / `Option+Right` emit `\x1bb` / `\x1bf` (when not in `application_cursor` / `kitty_keyboard`); `Option+Backspace` emits `\x1b\x7f`; `Option+Enter` emits `\x1b\r` (or `\x1b[13;{p}u` in Kitty mode).
- **`terminal-screen` focus recovery (`on_key` in `src/live.rs`)**:
  - Clicking `terminal-screen` gives focus to the hidden `terminal-input` (`Role::TextInput`) positioned at the terminal cursor so macOS IME candidate windows appear at the exact cursor cell. While text is composed they appear at the part that is changing, see "Text being composed".
  - If keyboard focus ever lands on `terminal-screen` itself (e.g. via Tab traversal or window restore), its `on_key` handler captures both control/special keys and plain `Space`/`Character` presses, forwards them to the PTY, and immediately calls `live.focus()` to restore focus to `terminal-input`.
- **Copy and paste with Zhuyin (`src/live.rs`)**
  - A focused text field reserves clipboard chords. The hidden terminal editor has no selection of its own, so window shortcuts alone cannot copy the grid.
  - Both `terminal-input` and `terminal-screen` opt into Surface's `translate_command_keys()`. When the IME reports a non-ASCII or unidentified key, macOS supplies the matching key from the last ASCII-capable layout.
  - `Live::key` handles `⌘C` and `⌘V` once. Copy uses the grid selection and paste respects the terminal's bracketed paste mode. Search and dialog fields retain their editor actions. During active composition, the IME owns the keys.

### ⌘V with a picture (`Live::paste`)

Issue [#301](https://github.com/chrischeng-c4/rusterm/issues/301). A terminal can only type text, so a picture cannot go to a program as such. Claude Code takes the picture from the clipboard itself when it gets an **empty bracketed paste** (`ESC[200~ESC[201~`).

| ⌘V, and the clipboard has | What is written |
|---|---|
| Text, also when a picture is there too | The text, as before |
| No text, or an empty text | An empty bracketed paste when the program has bracketed paste on, otherwise nothing |
| It cannot be read | Nothing, and the log says why |

- **Rusterm does not ask whether there is a picture.** It knows only that there is no text. The program decides what an empty paste means, and it looks at the clipboard itself anyway. So nothing of a picture is read or decoded, on no thread, and no second way to the clipboard is needed beside the one of Surface, which gives text only. The price is that a clipboard without a picture and without text gives an empty paste too. That adds no text in any program that was measured (below).
- **The program reads the clipboard later than ⌘V.** Rusterm cannot hold a picture back as it holds a text. When the clipboard changes before the program takes the paste, it gets the newer content.
- A ⌘C that is on its way is the text, as before. When it brings nothing, the clipboard counts as it was at ⌘V, so without a text the empty paste is written. When it fails, nothing is written.
- In a tab that still starts nothing is kept for a ⌘V without text: only its shell could take it, and a shell has no use for a picture.
- An empty paste adds no letters, so it does not make a half written line in Codex or Antigravity ([message-and-draft.md](message-and-draft.md)).
- `⌃V` goes to the program as `0x16`, as before. Claude Code reads a picture with it, and Codex asks for one.

Measured on 2026-12-24, each program in a pseudo terminal of its own, without a message sent. For the runs marked with * the program could not reach the clipboard at all, so the clipboard of the user was not touched. They show whether a program *asks* for a picture (`⌃V` gives an error or a notice then), not what it does with one.

| Program | An empty bracketed paste |
|---|---|
| Claude Code 2.1.358, a PNG and no text on the clipboard | `[Image #1]` |
| Claude Code 2.1.358 * | `Pasting…` for a moment, then nothing. The draft stays, and the next letters are taken |
| Codex 0.178.0 * | Nothing. It does not ask for the clipboard: `⌃V` says `Failed to paste image: clipboard unavailable`, the empty paste says nothing. So ⌘V brings no picture into Codex, and `⌃V` is the way there; with a picture it was not tried |
| Antigravity (`agy`) 1.6.0 | **Not known.** Without an account it stops at its sign-in page, and with the settings of the user write-protected it took no keys |
| `zsh` 5.9, `rush` * | Nothing, also in the middle of a line |
| `bash` 3.2 of macOS * | It has no bracketed paste, so nothing is written |
| `vim` of macOS * | The text, the cursor and the undo list stay. In normal mode the last row says `-- INSERT --` until the next command, although the mode is normal |

**A file that was copied in Finder** is not part of this. Its clipboard has a text, the name of the file, so ⌘V types that name without its folder; of several files only the first name, because Surface reads the first text. That is by reading the code, not measured. The full path needs a clipboard that gives files and a rule for quoting paths, and Rusterm has neither: it takes no dropped files today.

### Text being composed (#225)

Artboard, approved by the owner on 2026-12-23: [start, middle, covered text, end of line, after Enter](https://claude.ai/artifact/1hWafRMdBVZFFcFcoskNNy#artboard-Next-ime-composition).

While an input method composes, for example Zhuyin, Rusterm draws the text in the cells of the terminal (`src/composed.rs`). The hidden field `terminal-input` over the grid still takes the text, but draws nothing that can be seen.

- **Cells** are those of the terminal (`unicode-width`): a Chinese character or a Zhuyin symbol (U+3105–U+312F) takes two, a Latin letter or a space one, and a tone mark `ˊ ˇ ˋ ˙` one. A mark without a width stays with the letter before it.
- **Look**: the composed cells are opaque, with the terminal foreground and a thin underline. The part that the input method names with a range has the selection colour behind it and a thick underline in the cursor colour.
- **Cursor**: the cursor of the terminal, with the shape that the program set, at the place that the input method names, or at the start of the range when it names one. The program's cursor is hidden meanwhile. When the program hides its cursor, as agent interfaces do, the cursor of the composition is a block. When the input method names no place, there is no cursor, and macOS is told no new place for the candidate window. A program that has ended gets no cursor either.
- **Covered text**: the composition covers what the program drew under it, and so does its cursor behind the last character. Nothing is moved or sent. A wide character of the program that loses one half is not drawn. The buttons of a `! <cmd>` block move away from the text and its cursor as they do from output. ⌘+Click on the text ends the composition and opens nothing: what is under it cannot be seen. For the same reason ⌘ over the text or its cursor shows no link.
- **End of line**: it wraps to the next row from the left edge. A wide character that does not fit leaves the last cell blank. When it would pass the last row, the whole block is drawn higher by the rows that are missing. When the text is longer than the screen, the row of the cursor stays in view.
- **Candidate window**: macOS draws it, at the start of the part that is changing. That is the start of the range. When the input method names only a cursor, it is the start of the text in the row of the cursor, as rows a and d of the artboard show.
- **Confirm, cancel, change of tab**: only the confirmed text is sent. Cancel or a change of tab leaves nothing.

How it works: Surface tells the text and the range with `View::on_composition` (since v0.21.0). `Live` keeps them only until the composition ends, and the view draws them over the last screen of the program, so output goes on under the text and the text follows the cursor of the program. macOS gets the place of the candidate window from the caret of the field. The field is as wide as the caret, so Surface always scrolls it to the caret, and its left edge is that place: the width of the text in the font of the field does not count.

Limits:

- The characters stay in place after Enter when the program echoes them where its cursor is. A program that lays out its own input box can wrap a long line at another place.
- Between Enter and the echo of the program the text is not drawn, because only the program knows where it goes.
- A program that filled a row to its last cell has its cursor still on that cell. The text then starts on it, and after Enter the program goes on in the next row.
- A program that set an underline as its cursor: inside the part with the thick underline the two have the same colour, so the cursor is hard to see there.
- When the view is in the history and the cursor is not in it, the text is at the top left of the terminal.
- A cursor on the second half of a wide character counts as one on the character, so the text starts one cell further left than its echo. A mark without a width at the very start gets a cell of its own here; the program puts it on the letter before the cursor. Neither is expected with a real input method.

### The sign beside the cursor (#405)

Rusterm turns off, for its own window only, the small sign that macOS draws beside the text cursor: the sign of the input source, and the Caps Lock sign. Since macOS 14 the window of an app asks the window server for that sign each time the input source changes, and the first key press after the change can wait 0.3 to 0.5 s for the answer. A stack sample of the window's thread (`hideCursorAccessory`, `NSWindow close`, then the window server) showed this during Zhuyin typing, while the terminal itself had nothing to do. When the window starts, `src/input_sign.rs` registers `TSMLanguageIndicatorEnabled` = `false` with `NSUserDefaults registerDefaults:`, which is the lowest-ranked place a default can have. Nothing is written to disk, and any value that the user has set for the app or for the whole Mac still wins over it. What a user still sees is the input source in the menu bar, and the input method itself is the same. To get the sign back in Rusterm, run `defaults write com.faberline.rusterm TSMLanguageIndicatorEnabled -bool true` (the preview uses `com.faberline.rusterm.preview`) and start Rusterm again; `defaults delete` with the same arguments removes the value. No test shows whether the waits are gone in daily use: that is measured by the owner over a few hours of typing, and the numbers belong on #405.

### Claude Code `! <long shell>` Smart Paste (`paste_for_app` / `unwrap_bang_command`)

When pasting text (`⌘V`) or `⌘+Click`-ing a `! <cmd>` block:

1. `unwrap_bang_command` checks if the text starts with optional horizontal whitespace + `"! "`.
2. It unwraps TUI hard-wrapped continuation lines into a single clean command string:
   - Handles explicit trailing `\` line continuations.
   - Preserves deliberate token spaces when the previous line ended with horizontal whitespace.
   - Joins split tokens directly when `should_join_directly` detects split identifiers/flags/paths/UUIDs/SGR continuations (e.g. `hitl_` prefixes, leading `;`, hyphenated tokens, paths), inserting a single space otherwise.
3. Dispatch (`paste_for_app` / `encode_bang_command`):
   - **Inside Claude Code (`app == "claude-code"`)**: writes a standalone `b"!"` first so Claude Code's Ink TUI enters native `!` Bash Mode, then pastes the unwrapped `<cmd>` (wrapped in `\x1b[200~...\x1b[201~` when bracketed paste is active).
   - **Outside Claude Code (e.g., `rush` prompt)**: pastes `! <cmd>` as a single unwrapped line; `rush` strips the leading `! ` interactively and executes it with its real exit status.

### Floating Run, Terminal and Copy actions for `! <cmd>`

- Every visible `! <shell command>` block on the viewport (single-line, PTY `WRAPLINE`-wrapped, or TUI hard-wrapped) is scanned once per snapshot update (`links::visible_bang_blocks`) and cached in `Shown::bang_blocks` with zero per-frame scanning when idle.
- The overlay skips the cursor, the interactive input box and its shell-mode hints. Claude Code highlights submitted shell rows across the prompt and command. The overlay uses that styling even before the result appears, without hard-coding theme colors.
- An attached result marker (`⎿`), running indicator or queue notice also rules out the block. Rusterm checks this before joining continuation lines so status text cannot become part of a command. Suggestions elsewhere on the same screen remain available.
- Run, Copy and `⌘+Click` stop at the next Markdown list item or code fence. A separated list marker such as `- ` starts a new item. Options such as `-n` and `--flag` can still continue a command. Detection uses terminal cells and logical lines, with no transcript reads.
- **Run sends only what the screen shows.** Terminal output can be written by other people, so a command has no Run and no Terminal button, and `⌘+Click` types nothing, when any of these is true: it holds a control, zero width, bidirectional or other invisible character (`U+FFFC` and `U+16910` included; one list, used for links too), a variation selector (except one `U+FE0F` right after an emoji), or a space other than U+0020; a cell of its rows has less than 1.5:1 contrast between text and background (dim and inverse applied), or is concealed (SGR 8); or part of it is above or below the viewport. One function decides this for the buttons and for `⌘+Click` (`links::shows_all_of`). Releasing a button checks the current screen again. No message is shown; Copy stays.
- The rule prefers a missing button to a wrong one. A command with a CJK full width space, a joined emoji, or a selector that is alone or repeated has no Run button. The user can still copy it.
- Copy writes an invisible or control character as `<U+XXXX>`. So is every space but U+0020 and U+3000. `U+FE0E` or `U+FE0F` right after an emoji, a joiner between two emoji, and U+3000 are copied as they are. Text in the color of its background is copied as the text it is. Concealed text (SGR 8) is copied as blanks: the screen does not keep its characters.
- ⌘+Click takes the command from the frame drawn in the window at the press and sends it only while the terminal still shows that block. The release sends what was seen at the press. An address or a link of a program's own is not opened when a part of it cannot be read (`cells::readable`).
- Concealed text, the blank before a wrapped wide character and the rows outside the view come from `rustermd`. A released `hangard` of the old app (Hangar) speaks protocol 1 and was never connected, so its frames were never read. Only a `hangard` that the old app Hangar built from `main` between protocol 2 and pull request 130 was connected and lacked them.
- The list covers the characters known to draw nothing; it depends on the font and cannot be complete.
- The buttons never cover the text of a command. They sit on the command when its text ends left of them; else on the free row below, else on the free row above, else they are not shown.
- Each group of buttons sits at the right edge, centered vertically within its block or row. Adjacent blocks keep separate hit areas even at minimum zoom.
- Hovering Run or Copy lightly tints every row of that command, including wrapped arguments. The tint stops before the next command or list item and clears when the pointer leaves the button. It cannot take input or change the grid, selection or clipboard.
- A held press is cancelled if the command or its row span changes before release. Unrelated output preserves the same action. Only releasing over the original button activates it.
- `Live::view` renders a floating action pill above `terminal-screen` at the right edge of each suggested command. The buttons are centered vertically in its rows, leaving at least one pixel of separation between adjacent commands. Height is capped at 24 px. Submitted commands, results and temporary TTY tabs have no action buttons.
  - **Run (`▷`, `PlayArrow`)**: executes the unwrapped command via `Live::run_bang_command` (in Claude Code, sends `!`, waits 35 ms off the UI thread, pastes `<cmd>`, waits 20 ms, then sends `\r`; in normal shells, writes `paste(<cmd>) + \r` synchronously), scrolls to bottom, and restores focus to `terminal-input`.
  - **Terminal (`>_`, `Terminal`)** runs the suggested shell text as one quoted argument to `rusterm tty -- /bin/sh -c`. If a suggestion already begins with `rusterm tty --`, the button runs it directly to avoid nested terminals. It uses the same input path as Run, including Claude Code's Bash mode. The temporary terminal takes keyboard focus and returns only the outcome when the command exits. A click on a stale command must do nothing.
  - **Copy (`❐`, `ContentCopy`)**: copies the unwrapped command to the clipboard (`Live::copy_bang_command`) and keeps focus on `terminal-input`.

## 3. Font Fallback & Color Emoji Rendering

### Zero-Copy `mmap` System & User Fallback Fonts (`src/look.rs`)

- Embedded bundled fonts (`assets/fonts/`):
  - Terminal: `JetBrainsMono-Regular.ttf` & `JetBrainsMono-Bold.ttf` (at load time, `without_ligatures` rewrites `GSUB` `calt` -> `calu` in memory so `=>` renders as two cells without modifying font files on disk).
  - UI: static `RobotoFlex-Regular.ttf` (400) & `RobotoFlex-Medium.ttf` (500).
- `system_fallback_font_paths()` registers macOS fallback fonts via `HostConfig::with_font_file` (zero-copy `mmap`, never copying the ~183 MB `Apple Color Emoji.ttc` into heap memory; missing paths are skipped gracefully):
  1. `/System/Library/Fonts/Menlo.ttc`
  2. `/System/Library/Fonts/Apple Symbols.ttf` (covers TUI glyphs like `⏵`, `⏸`, `⏺`, `⎿`)
  3. `/System/Library/Fonts/Supplemental/STIXTwoMath.otf`
  4. `/System/Library/Fonts/ZapfDingbats.ttf`
  5. `/System/Library/Fonts/Apple Braille.ttf` (Braille spinners)
  6. `/System/Library/Fonts/Apple Color Emoji.ttc`
- User symbol/Nerd/Powerline fonts in `~/Library/Fonts` and `/Library/Fonts`: `collect_user_symbol_fonts(..., 4)` selects up to 4 non-italic font files matching `nerd`, `powerline`, or `symbols` (prioritizing `Symbols`, `Regular`, and plain `Bold` faces so bold Nerd Font icons match weight 700 directly).

### `zerowidth()` Grapheme Cluster Preservation (`src/terminal/screen.rs` -> `src/cells.rs`)

- `alacritty_terminal` stores trailing zero-width codepoints (variation selector `VS16` `U+FE0F`, combining marks, ZWJ `U+200D`, Regional Indicator pairs) on `cell.zerowidth()` rather than in `cell.c`.
- `screen::snapshot_cell` reads `cell.zerowidth()` and stores non-empty sequences in `Cell.extra: Option<Arc<str>>` (skipping `WIDE_CHAR_SPACER`, `HIDDEN`, and `\t`).
- `line_span` also appends `cell.zerowidth()` codepoints with the owning cell's `(start, end)` span so logical line reconstruction, text copying, and link detection preserve emoji and combining marks accurately.
- `cells::convert` forwards `cell.extra` via `surface::Cell::with_extra(Arc::clone(extra))` so `surface-wgpu` shapes the full `VS16`/ZWJ/flag emoji cluster (e.g. `⚠️`, `⏸️`, `👨‍💻`, `🇹🇼`) as a single color emoji run.

## ⌘+Click on a file

The path comes from the text on the screen, so a click must not run anything. Only what is known to be a document is opened; everything else is revealed in Finder (`open -R`). `opening::only_shows` decides, from the file and from what macOS says about it (its default application, its type, whether a folder is a package).

Opened:

- a folder that is no package and that Finder opens;
- text: plain text, source code, JSON, CSV, XML, YAML, TOML, RTF and HTML, and a file of a type macOS does not know that reads as text, when its default application is a known editor;
- pictures (SVG included), PDF, audio and video;
- Office documents without macros (`.docx`, `.xlsx`, `.pptx`) and iWork documents;
- archives that Archive Utility unpacks.

HTML and SVG open in the browser and run there, as a web address does.

A second check comes first and cannot be passed by the type: apps, commands, installers, disk images, location files and other extensions on the list; Mach-O programs, installer packages and Finder aliases by their content; a link that leads to any of these; a file with no default application, or whose application runs it. A text file or script that can run (execute permission, `#!`, or a script type) opens only in a known editor (`EDITORS` in `src/opening.rs`). The execute bit does not matter for pictures, PDF, audio and video.

Limits: the lists cannot name every program that runs the documents it owns. The file can change between the look and the opening. An iWork or RTFD document that is saved as a folder, and the old Office formats, are revealed.
