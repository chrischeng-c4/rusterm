//! Synthetic RED tests for split-pane Codex input-box detection
//! (`docs/codex.md` — "Pending layout hypothesis: left-side Command Center split").
//!
//! Uses only synthetic VT100 frames passed to `crate::input_box::read_codex`.
//! Does not read real terminal screens, spawn real agents, or touch user data.

use crate::input_box::{read_codex, Content};
use crate::terminal::snapshot_from_vt;

const COLS: usize = 100;
const ROWS: usize = 14;
const LEFT_WIDTH: usize = 28;
const RIGHT_START: usize = LEFT_WIDTH + 1;
const RIGHT_WIDTH: usize = COLS - RIGHT_START;
const BOX_BG: &str = "\x1b[48;2;30;30;30m";
const RESET: &str = "\x1b[m";

struct SplitOptions<'a> {
    divider: char,
    break_divider_row: Option<usize>,
    left_decoy: bool,
    prompt_text: &'a str,
    shell: bool,
    dim_prompt: bool,
    cursor_visible: bool,
    /// 0-based `(row, col)` override; `None` puts cursor at the normal empty or
    /// end-of-draft position inside the right-pane box.
    cursor_override: Option<(usize, usize)>,
    menu_above: bool,
}

impl Default for SplitOptions<'_> {
    fn default() -> Self {
        Self {
            divider: '│',
            break_divider_row: None,
            left_decoy: true,
            prompt_text: "",
            shell: false,
            dim_prompt: false,
            cursor_visible: true,
            cursor_override: None,
            menu_above: false,
        }
    }
}

fn pad_to(text: &str, width: usize) -> String {
    let used = text.chars().count();
    format!("{text}{}", " ".repeat(width.saturating_sub(used)))
}

fn render_split(opts: &SplitOptions<'_>) -> String {
    let mut lines = Vec::with_capacity(ROWS);
    let prompt_row = 7usize;

    for row in 0..ROWS {
        let left_raw = if opts.left_decoy && row == 4 {
            "\x1b[1m›\x1b[22m Command Center"
        } else if row == 1 {
            "  Command Center"
        } else if row == 2 {
            "  tab-alpha"
        } else {
            ""
        };
        let left_plain_len = if opts.left_decoy && row == 4 {
            "› Command Center".chars().count()
        } else {
            left_raw.chars().count()
        };
        let left = format!(
            "{left_raw}{}",
            " ".repeat(LEFT_WIDTH.saturating_sub(left_plain_len))
        );

        let div = if opts.break_divider_row == Some(row) {
            ' '
        } else {
            opts.divider
        };

        let right = match row {
            1 => pad_to(">_ OpenAI Codex (synthetic)", RIGHT_WIDTH),
            3 => format!(
                "\x1b[1;2m› \x1b[m{}",
                pad_to("SENT<previous message>", RIGHT_WIDTH - 2)
            ),
            4 if opts.menu_above => pad_to("› fileone.txt  ./", RIGHT_WIDTH),
            5 if opts.menu_above => pad_to("enter/tab insert · esc close", RIGHT_WIDTH),
            6 => format!("{BOX_BG}{}{RESET}", " ".repeat(RIGHT_WIDTH)),
            7 => {
                let sign = match (opts.shell, opts.dim_prompt) {
                    (true, false) => "\x1b[1;38;5;9m!\x1b[22;39m ",
                    (true, true) => "\x1b[1;2;38;5;9m!\x1b[22;39m ",
                    (false, false) => "\x1b[1m›\x1b[22m ",
                    (false, true) => "\x1b[1;2m›\x1b[22m ",
                };
                if opts.prompt_text.is_empty() && !opts.shell {
                    let hint = "Ask Codex to do anything";
                    let used = 2 + hint.chars().count();
                    format!(
                        "{BOX_BG}{sign}\x1b[2m{hint}\x1b[22m{}{RESET}",
                        " ".repeat(RIGHT_WIDTH.saturating_sub(used))
                    )
                } else {
                    let used = 2 + opts.prompt_text.chars().count();
                    format!(
                        "{BOX_BG}{sign}{}{}{RESET}",
                        opts.prompt_text,
                        " ".repeat(RIGHT_WIDTH.saturating_sub(used))
                    )
                }
            }
            8 => format!("{BOX_BG}{}{RESET}", " ".repeat(RIGHT_WIDTH)),
            9 => pad_to("  synthetic · /work", RIGHT_WIDTH),
            10 if opts.shell => pad_to("          Shell mode", RIGHT_WIDTH),
            10 => pad_to("  ← for agents · ? for shortcuts", RIGHT_WIDTH),
            _ => " ".repeat(RIGHT_WIDTH),
        };

        lines.push(format!("{left}{div}{right}"));
    }

    let (cursor_row, cursor_col) = opts.cursor_override.unwrap_or_else(|| {
        let col = if opts.prompt_text.is_empty() {
            RIGHT_START + 2
        } else {
            RIGHT_START + 2 + opts.prompt_text.chars().count()
        };
        (prompt_row, col)
    });
    let mut out = format!("\x1b[?1049h\x1b[?2004h\x1b[H\x1b[J{}", lines.join("\r\n"));
    if opts.cursor_visible {
        // VT cursor addressing is 1-based.
        out.push_str(&format!(
            "\x1b[{};{}H\x1b[?25h",
            cursor_row + 1,
            cursor_col + 1
        ));
    } else {
        out.push_str("\x1b[?25l");
    }
    out
}

fn read_split(opts: &SplitOptions<'_>) -> Option<crate::input_box::CodexBox> {
    let vt = render_split(opts);
    read_codex(&snapshot_from_vt(COLS as u16, ROWS as u16, vt.as_bytes()))
}

#[test]
fn full_width_codex_box_control_still_reads_empty_and_draft() {
    let empty_vt = format!(
        "\x1b[?1049h\x1b[?2004h\x1b[H\x1b[J\
         {BOX_BG}{pad}{RESET}\r\n\
         {BOX_BG}\x1b[1m›\x1b[22m \x1b[2mAsk Codex to do anything\x1b[22m{rest}{RESET}\r\n\
         {BOX_BG}{pad}{RESET}\r\n\
         \x1b[2;3H\x1b[?25h",
        pad = " ".repeat(COLS),
        rest = " ".repeat(COLS - 2 - "Ask Codex to do anything".len()),
    );
    let box_empty = read_codex(&snapshot_from_vt(COLS as u16, 6, empty_vt.as_bytes()))
        .expect("full-width empty codex box must parse");
    assert_eq!(box_empty.content, Content::Empty);
    assert!(!box_empty.shell);

    let draft_text = "draft text";
    let draft_vt = format!(
        "\x1b[?1049h\x1b[?2004h\x1b[H\x1b[J\
         {BOX_BG}{pad}{RESET}\r\n\
         {BOX_BG}\x1b[1m›\x1b[22m {draft_text}{rest}{RESET}\r\n\
         {BOX_BG}{pad}{RESET}\r\n\
         \x1b[2;{}H\x1b[?25h",
        3 + draft_text.len(),
        pad = " ".repeat(COLS),
        rest = " ".repeat(COLS - 2 - draft_text.len()),
    );
    let box_draft = read_codex(&snapshot_from_vt(COLS as u16, 6, draft_vt.as_bytes()))
        .expect("full-width draft codex box must parse");
    assert_eq!(box_draft.content, Content::Draft(draft_text.to_owned()));
}

#[test]
fn split_pane_codex_empty_box_with_vertical_divider_is_readable() {
    let got = read_split(&SplitOptions::default())
        .expect("right-pane empty codex box behind straight vertical divider must be recognized");
    assert_eq!(got.content, Content::Empty);
    assert!(!got.shell);
    assert!(!got.menu);
}

#[test]
fn split_pane_codex_tracks_paste_clear_stuck_and_post_paste_menu() {
    let before = read_split(&SplitOptions::default()).expect("empty before paste");
    assert_eq!(before.content, Content::Empty);

    let pasted = read_split(&SplitOptions {
        prompt_text: "one / two",
        ..SplitOptions::default()
    })
    .expect("draft after paste");
    assert_eq!(pasted.content, Content::Draft("one / two".to_owned()));

    let menu_after = read_split(&SplitOptions {
        prompt_text: "one @ref",
        menu_above: true,
        ..SplitOptions::default()
    })
    .expect("box with menu open");
    assert!(menu_after.menu, "open menu above box must block Enter");

    let cleared = read_split(&SplitOptions::default()).expect("empty after Enter");
    assert_eq!(cleared.content, Content::Empty);
}

#[test]
fn split_pane_codex_rejects_ambiguous_or_unsafe_states() {
    // 1. Left-pane decoy prompt must never be accepted.
    assert!(
        read_split(&SplitOptions {
            cursor_override: Some((4, 2)),
            ..SplitOptions::default()
        })
        .is_none(),
        "cursor in left Command Center pane must not match"
    );
    // 2. Broken vertical divider inside box region must not match.
    assert!(
        read_split(&SplitOptions {
            break_divider_row: Some(7),
            ..SplitOptions::default()
        })
        .is_none(),
        "broken vertical divider must not match"
    );
    // 3. Dim history prompt must never be treated as editable box.
    assert!(
        read_split(&SplitOptions {
            dim_prompt: true,
            ..SplitOptions::default()
        })
        .is_none(),
        "dim history prompt must not match"
    );
    // 4. Hidden cursor must not match (questions / permission dialogs hide cursor).
    assert!(
        read_split(&SplitOptions {
            cursor_visible: false,
            ..SplitOptions::default()
        })
        .is_none(),
        "hidden cursor must not match"
    );
    // 5. Cursor misplaced outside the right-pane box must not match.
    assert!(
        read_split(&SplitOptions {
            cursor_override: Some((9, RIGHT_START + 2)),
            ..SplitOptions::default()
        })
        .is_none(),
        "cursor below box must not match"
    );
    // 6. Existing draft or shell mode must never report Content::Empty.
    if let Some(draft) = read_split(&SplitOptions {
        prompt_text: "user draft",
        ..SplitOptions::default()
    }) {
        assert_ne!(draft.content, Content::Empty);
    }
    if let Some(shell) = read_split(&SplitOptions {
        shell: true,
        ..SplitOptions::default()
    }) {
        assert!(shell.shell);
        assert_ne!(shell.content, Content::Empty);
    }
}
