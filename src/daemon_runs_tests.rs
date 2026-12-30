//! The shorter form of the screen between `rustermd` and the window (#335):
//! fixed lines of it, all four combinations of an old and a new side, every
//! field of a screen and of a cell, broken answers, and the measurement.

use serde::Deserialize;
use serde_json::{json, Value};

use super::*;
use crate::daemon::runs_form::RunsScreen;

/// The question of a window with #335, to the letter.
const QUESTION: &str = r#"{"op":"snapshot","id":7,"forms":["runs"]}"#;

/// `rustermd` of before #335, as far as it reads this question.
#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum OldRequest {
    Snapshot { id: SessionId },
}

fn runs_line(screen: &Snapshot) -> String {
    line_of(&DaemonResponse::Runs(RunsScreen::of(screen)))
}

fn cell(character: char, foreground: Color, background: Color, flags: CellFlags) -> Cell {
    Cell {
        character,
        extra: None,
        foreground,
        background,
        flags,
    }
}

fn text_cell(character: char) -> Cell {
    cell(character, Color::Default, Color::Default, CellFlags::NONE)
}

/// A screen of 6x2 with a colour, a wide character, a mark, blanks and the last
/// column of a wrapped row.
fn small() -> Snapshot {
    let red = Color::Indexed(1);
    let none = CellFlags::NONE;
    let mut cells = vec![
        cell('a', red, Color::Default, none),
        cell('b', red, Color::Default, none),
        cell('終', Color::Default, Color::Default, CellFlags::WIDE),
        text_cell('\0'),
        text_cell(' '),
        text_cell(' '),
        cell('e', Color::Rgb(1, 2, 3), Color::Default, none),
    ];
    cells[6].extra = Some("\u{301}".into());
    cells.extend((0..4).map(|_| text_cell(' ')));
    cells.push(cell(
        '\0',
        Color::Default,
        Color::Default,
        CellFlags::WRAPLINE,
    ));
    Snapshot {
        size: Size {
            columns: 6,
            rows: 2,
        },
        cells: cells.into(),
        ..empty_snapshot()
    }
}

/// The answer of a `rustermd` for [`small`], to the letter.
fn small_line() -> String {
    let screen = Snapshot {
        cells: Arc::new([]),
        ..small()
    };
    format!(
        "{{\"kind\":\"runs\",\"snapshot\":{},\"cells\":{{\"text\":\"ab終  e    \\u0000\",\
         \"runs\":[[2,2,0,0],[1,0,0,8],[2,0,0,0],[1,16843267,0,0],[4,0,0,0],[1,0,0,128]],\
         \"marks\":[[6,\"\u{301}\"]]}}}}",
        serde_json::to_string(&screen).unwrap()
    )
}

#[test]
fn a_fixed_screen_is_written_and_read_as_these_runs() {
    assert_eq!(runs_line(&small()), small_line());
    assert!(straight(&small_line()) == small());
}

#[test]
fn the_window_names_the_form_in_its_question() {
    assert_eq!(
        serde_json::to_string(&DaemonRequest::screen_of(7)).unwrap(),
        QUESTION
    );
    // A window before #335 names nothing.
    assert_eq!(
        serde_json::to_string(&ASK).unwrap(),
        r#"{"op":"snapshot","id":7}"#
    );
    // A `rustermd` before #335 skips the name.
    let OldRequest::Snapshot { id } = serde_json::from_str(QUESTION).unwrap();
    assert_eq!(id, 7);
}

#[test]
fn a_new_window_reads_the_answer_of_an_old_rustermd() {
    let asked = DaemonRequest::screen_of(7);
    let answer = asked.read_answer(SCREEN_OF_0_8_1).unwrap();
    assert_eq!(line_of(&answer), SCREEN_OF_0_8_1);
}

#[test]
fn the_client_asks_for_runs() {
    let socket = PathBuf::from(format!("/tmp/hg-runs-ask-{}.sock", std::process::id()));
    let _ = fs::remove_file(&socket);
    let asked = Arc::new(Mutex::new(Vec::new()));
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let heard = Arc::clone(&asked);
    thread::spawn(move || {
        for stream in listener.incoming() {
            let asked = Arc::clone(&heard);
            thread::spawn(move || {
                let mut stream = stream.unwrap();
                for request in BufReader::new(stream.try_clone().unwrap()).lines() {
                    let Ok(request) = request else { return };
                    let answer = match serde_json::from_str(&request).unwrap() {
                        DaemonRequest::Snapshot { .. } => {
                            asked.lock().unwrap().push(request.clone());
                            screen_line(full())
                        }
                        _ => line_of(&DaemonResponse::Hello(HelloInfo {
                            protocol_version: DAEMON_PROTOCOL_VERSION,
                            daemon_pid: 1,
                            uptime_secs: 1,
                            session_count: 1,
                            supports_atomic_delivery: false,
                            supports_delivery_auth: false,
                            supports_loop_gate: false,
                            supports_human_command_steps: false,
                        })),
                    };
                    if stream.write_all(format!("{answer}\n").as_bytes()).is_err() {
                        return;
                    }
                }
            });
        }
    });
    let client = DaemonClient::connect(&socket).unwrap();
    assert!(client.snapshot(7).unwrap() == full());
    assert_eq!(*asked.lock().unwrap(), [QUESTION]);
    let _ = fs::remove_file(&socket);
}

/// The answer of a real `rustermd` to the line of a question.
fn answer_of(conn: &mut RpcConn, question: &str) -> String {
    conn.writer
        .write_all(format!("{question}\n").as_bytes())
        .unwrap();
    let mut line = String::new();
    conn.reader.read_line(&mut line).unwrap();
    line.trim_end().to_owned()
}

#[test]
fn a_rustermd_sends_runs_only_to_who_names_them() {
    let folder = PathBuf::from(format!("/tmp/hg-runs-real-{}", std::process::id()));
    let _ = fs::remove_dir_all(&folder);
    fs::create_dir_all(&folder).unwrap();
    let socket = folder.join("d.sock");
    let printed = folder.join("screen");
    fs::write(&printed, print_of(&colourful(40, 6))).unwrap();
    let server = DaemonServer::start(&socket).unwrap();
    let client = DaemonClient::connect(&socket).unwrap();
    let mut options = SpawnOptions::new("/bin/sh", "/")
        .args(["-c", "cat \"$1\"; exec cat > /dev/null", "sh"])
        .args([&printed])
        .env("PATH", "/usr/bin:/bin")
        .size(40, 6);
    options.alone();
    let request = SpawnSessionRequest::from_options("runs".into(), options, false);
    let id = client.spawn_session(request).unwrap().id;
    let end = Instant::now() + Duration::from_secs(60);
    while client.snapshot(id).unwrap().title.as_deref() != Some("printed") {
        assert!(Instant::now() < end, "the screen did not come");
        thread::sleep(Duration::from_millis(20));
    }

    let mut conn = RpcConn::connect(&socket).unwrap();
    let mut ask = |forms: &str| {
        let question = format!(r#"{{"op":"snapshot","id":{id}{forms}}}"#);
        answer_of(&mut conn, &question)
    };
    let today = ask("");
    assert!(today.starts_with(r#"{"kind":"snapshot""#), "{today:.60}");
    // A name that this `rustermd` does not know says nothing.
    assert_eq!(ask(r#","forms":["later"]"#), today);
    assert_eq!(ask(r#","forms":[]"#), today);
    let runs = ask(r#","forms":["runs"]"#);
    assert!(runs.starts_with(r#"{"kind":"runs""#), "{runs:.60}");
    assert_eq!(ask(r#","forms":["later","runs"]"#), runs);
    assert!(
        runs.len() * 2 < today.len(),
        "{} and {}",
        runs.len(),
        today.len()
    );
    let screen = straight(&today);
    assert!(straight(&runs) == screen);
    assert!(client.snapshot(id).unwrap() == screen);

    client.close_session(id).unwrap();
    server.shutdown();
    server.join();
    let _ = fs::remove_dir_all(&folder);
}

#[test]
fn a_screen_in_runs_is_read_without_an_allocation_for_each_cell() {
    for (name, screen, marks) in [
        ("plain", plain(200, 60), 0),
        ("full", colourful(200, 60), 120),
        ("worst", worst(200, 60), 0),
    ] {
        let line = runs_line(&screen) + "\n";
        let (mut conn, answers) = answering();
        let limit = 100 + 2 * marks;
        for way in ["call", "call_patiently"] {
            answers.send(line.clone().into_bytes()).unwrap();
            let (count, answer) = allocations(|| match way {
                "call" => conn.call(&ASK),
                _ => ask_patiently(&mut conn),
            });
            let DaemonResponse::Snapshot { snapshot } = answer.unwrap() else {
                panic!("{name}, {way}: not a screen");
            };
            assert!(snapshot == screen, "{name}, {way}: another screen");
            assert!(count <= limit, "{name}, {way}: {count} allocations");
        }
    }
}

/// A screen with something in every field of the screen and of a cell. The
/// patterns below name each field, so a new one must be put in here.
fn every_field() -> Snapshot {
    let colours = [
        Color::Default,
        Color::Indexed(0),
        Color::Indexed(255),
        Color::Rgb(0, 0, 0),
        Color::Rgb(255, 255, 255),
        Color::Rgb(1, 2, 3),
    ];
    let mut cells: Vec<Cell> = (0..=255u8)
        .map(|bits| {
            let at = usize::from(bits);
            cell(
                ['a', ' ', '\0', '終', '"', '\\', '\u{7}', '😀'][at % 8],
                colours[at % colours.len()],
                colours[(at / 7) % colours.len()],
                CellFlags::from_bits(bits),
            )
        })
        .collect();
    let wide = CellFlags::WIDE;
    let blue = Color::Indexed(4);
    // A wide character with its second cell, one with a mark there, one with
    // another colour there, and one with something else after it.
    for (second, mark, colour) in [
        ('\0', None, Color::Default),
        ('\0', Some("\u{fe0f}"), Color::Default),
        ('\0', None, blue),
        ('x', None, Color::Default),
    ] {
        cells.push(cell('面', Color::Default, Color::Default, wide));
        let mut after = cell(second, colour, Color::Default, CellFlags::NONE);
        after.extra = mark.map(Into::into);
        cells.push(after);
    }
    // Blanks of each kind that is seen, more than are a run of their own.
    for flags in [
        CellFlags::INVERSE,
        CellFlags::UNDERLINE,
        CellFlags::STRIKETHROUGH,
        CellFlags::WRAPLINE,
        CellFlags::NONE,
    ] {
        cells.extend((0..20).map(|_| cell(' ', Color::Default, blue, flags)));
    }
    cells[3].extra = Some("\u{301}\u{200d}".into());
    cells.resize(400, text_cell(' '));
    cells[399] = cell('\0', Color::Default, Color::Default, CellFlags::WRAPLINE);
    // A cursor in a wide cell.
    cells[40] = cell('畫', Color::Default, Color::Default, wide);
    cells[41] = text_cell('\0');
    let screen = Snapshot {
        size: Size {
            columns: 40,
            rows: 10,
        },
        cells: cells.into(),
        cursor: Some(Cursor {
            column: 1,
            row: 1,
            shape: CursorShape::Underline,
            blinking: false,
        }),
        cursor_cell: Some((1, 1)),
        title: Some("終 \"title\"".into()),
        bells: u64::MAX,
        alternate_screen: true,
        bracketed_paste: true,
        application_cursor: true,
        mouse_mode: MouseMode::Motion,
        sgr_mouse: true,
        alternate_scroll: false,
        keyboard_flags: crate::terminal::KeyboardFlags::SUPPORTED,
        history: 100_000,
        scroll_offset: 99_999,
        exit: Some(ExitStatus::Signal(15)),
        links: vec![LinkRun {
            row: 9,
            start: 0,
            end: 39,
            uri: "https://example.com/".into(),
        }],
        above: full().cells.iter().cycle().take(80).cloned().collect(),
        above_cut: true,
        below: colourful(40, 1).cells,
    };
    let Snapshot {
        size: _,
        cells: _,
        cursor: _,
        cursor_cell: _,
        title: _,
        bells: _,
        alternate_screen: _,
        bracketed_paste: _,
        application_cursor: _,
        mouse_mode: _,
        sgr_mouse: _,
        alternate_scroll: _,
        keyboard_flags: _,
        history: _,
        scroll_offset: _,
        exit: _,
        links: _,
        above: _,
        above_cut: _,
        below: _,
    } = &screen;
    let Cell {
        character: _,
        extra: _,
        foreground: _,
        background: _,
        flags: _,
    } = &screen.cells[0];
    screen
}

#[test]
fn every_field_of_a_screen_and_of_a_cell_goes_there_and_back() {
    let screen = every_field();
    assert!(straight(&runs_line(&screen)) == screen);
    let empty = empty_snapshot();
    assert!(straight(&runs_line(&empty)) == empty);
}

/// Numbers that look random and are the same in each run.
struct Numbers(u64);

impl Numbers {
    fn below(&mut self, end: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % end as u64) as usize
    }

    /// So many cells, in stretches of the same kind, short and long.
    fn cells(&mut self, count: usize) -> Arc<[Cell]> {
        let colours = [Color::Default, Color::Indexed(1), Color::Rgb(9, 8, 7)];
        let flags = [0, 1, 8, 9, 128, 136];
        let mut cells = Vec::new();
        while cells.len() < count {
            let mut one = cell(
                [' ', ' ', 'a', '終', '\0'][self.below(5)],
                colours[self.below(3)],
                colours[self.below(3)],
                CellFlags::from_bits(flags[self.below(flags.len())]),
            );
            if self.below(9) == 0 {
                one.extra = Some("\u{301}".into());
            }
            let pair = one.flags.contains(CellFlags::WIDE) && self.below(3) > 0;
            let longest = [3, 40][self.below(2)];
            for _ in 0..=self.below(longest) {
                cells.push(one.clone());
                if pair {
                    let flags = CellFlags::from_bits(one.flags.bits() & !CellFlags::WIDE.bits());
                    cells.push(cell('\0', one.foreground, one.background, flags));
                }
            }
        }
        cells.truncate(count);
        cells.into()
    }
}

#[test]
fn random_screens_go_there_and_back() {
    let mut numbers = Numbers(0x2545_f491_4f6c_dd1d);
    for round in 0..3000 {
        let (columns, rows) = (1 + numbers.below(60), 1 + numbers.below(5));
        let mut screen = empty_snapshot();
        screen.size = Size {
            columns: columns as u16,
            rows: rows as u16,
        };
        screen.cells = numbers.cells(columns * rows);
        let above = columns * numbers.below(3);
        screen.above = numbers.cells(above);
        let below = columns * numbers.below(3);
        screen.below = numbers.cells(below);
        let line = runs_line(&screen);
        assert!(straight(&line) == screen, "{round}: {line}");
    }
}

/// An answer in runs for a screen of this size, with `cells` as they are given.
fn answer(columns: u16, rows: u16, cells: Value, more: &[(&str, Value)]) -> String {
    let screen = Snapshot {
        size: Size { columns, rows },
        cells: Arc::new([]),
        ..empty_snapshot()
    };
    let mut answer = json!({"snapshot": screen, "cells": cells});
    for (name, value) in more {
        answer[*name] = value.clone();
    }
    // The kind stands first, as `rustermd` writes it.
    format!(r#"{{"kind":"runs",{}"#, &answer.to_string()[1..])
}

fn blanks(count: u64) -> Value {
    json!({"text": "", "runs": [[count, 0, 0, 256]]})
}

#[test]
fn a_run_of_blanks_of_any_length_is_read() {
    let line = answer(
        4,
        1,
        json!({"text": "  ", "runs": [[2, 0, 0, 256], [2, 0, 0, 0]]}),
        &[],
    );
    let screen = straight(&line);
    assert!(screen.cells.iter().all(|cell| *cell == text_cell(' ')));
}

#[test]
fn sixteen_blanks_are_a_run_and_fewer_are_in_the_text() {
    for (count, text, style) in [(15, 15, 0), (16, 0, 256)] {
        let mut screen = empty_snapshot();
        screen.size = Size {
            columns: count,
            rows: 1,
        };
        screen.cells = (0..count).map(|_| text_cell(' ')).collect();
        let line: Value = serde_json::from_str(&runs_line(&screen)).unwrap();
        assert_eq!(line["cells"]["text"].as_str().unwrap().len(), text);
        assert_eq!(line["cells"]["runs"], json!([[count, 0, 0, style]]));
    }
}

/// Answers in runs that are not a screen: each is wrong in one thing.
fn not_screens() -> Vec<(&'static str, String)> {
    let cells = |cells| answer(4, 1, cells, &[]);
    let one = |count: u64, foreground: u64, style: u64, text: &str| {
        cells(json!({"text": text, "runs": [[count, foreground, 0, style]]}))
    };
    let many = |count: u64, style: u64| {
        cells(json!({"text": "", "runs": vec![[count, 0, 0, style]; 5000]}))
    };
    let marked =
        |at: u64| cells(json!({"text": "", "runs": [[4, 0, 0, 256]], "marks": [[at, "x"]]}));
    let beside = |name: &'static str, value| answer(4, 1, blanks(4), &[(name, value)]);
    let with_cells = answer(4, 1, blanks(4), &[]).replacen(
        r#""cells":[]"#,
        &format!(r#""cells":{}"#, json!(plain(4, 1).cells.to_vec())),
        1,
    );
    vec![
        ("too wide", answer(1001, 1, blanks(1001), &[])),
        ("too high", answer(1, 1001, blanks(1001), &[])),
        (
            "the largest size",
            answer(u16::MAX, u16::MAX, blanks(4_294_836_225), &[]),
        ),
        ("no columns", answer(0, 1, blanks(0), &[])),
        ("no rows", answer(1, 0, blanks(0), &[])),
        ("too few cells", cells(blanks(3))),
        ("too many cells", cells(blanks(5))),
        ("no runs", cells(json!({"text": "", "runs": []}))),
        ("a huge run", cells(blanks(u64::from(u32::MAX)))),
        ("a run over u32", cells(blanks(u64::from(u32::MAX) + 1))),
        ("a run at u64", cells(blanks(u64::MAX))),
        (
            "a huge run of wide ones",
            one(u64::from(u32::MAX), 0, 8, "a"),
        ),
        ("many huge runs", many(u64::from(u32::MAX), 8)),
        ("many runs", many(4, 256)),
        ("wide ones that double over", one(3, 0, 8, "abc")),
        (
            "a run of nothing",
            cells(json!({"text": "", "runs": [[0, 0, 0, 256], [4, 0, 0, 256]]})),
        ),
        ("too little text", one(4, 0, 0, "abc")),
        ("too much text", one(4, 0, 0, "abcde")),
        ("too little text for wide ones", one(2, 0, 8, "a")),
        ("no colour", one(4, 257, 0, "abcd")),
        (
            "no colour below the full ones",
            one(4, 0xff_ffff, 0, "abcd"),
        ),
        (
            "no colour above the full ones",
            one(4, 0x200_0000, 0, "abcd"),
        ),
        ("no style", one(4, 0, 1024, "abcd")),
        ("blanks that stand alone", one(4, 0, 256 | 512 | 8, "")),
        ("alone and not wide", one(4, 0, 512, "abcd")),
        ("a mark outside", marked(4)),
        ("a mark far outside", marked(u64::from(u32::MAX))),
        ("cells in the screen", with_cells),
        ("a part of a row above", beside("above", blanks(3))),
        ("too many rows above", beside("above", blanks(4 * 129))),
        ("too many rows below", beside("below", blanks(4 * 129))),
        (
            "a huge row below",
            beside("below", blanks(u64::from(u32::MAX))),
        ),
        ("no cells", r#"{"kind":"runs"}"#.to_owned()),
    ]
}

#[test]
fn a_broken_answer_in_runs_is_an_error_and_never_a_screen() {
    // The answers below are wrong in one thing each: these are right.
    assert!(straight(&answer(4, 1, blanks(4), &[])).cells.len() == 4);
    let rows = answer(4, 1, blanks(4), &[("above", blanks(4 * 128))]);
    assert_eq!(straight(&rows).above.len(), 512);
    let good = screen_line(full()) + "\n";
    for (name, line) in not_screens() {
        let (mut conn, answers) = answering();
        for _ in 0..2 {
            answers.send(format!("{line}\n").into_bytes()).unwrap();
            answers.send(good.clone().into_bytes()).unwrap();
        }
        for patiently in [false, true] {
            let ask = |conn: &mut RpcConn| match patiently {
                true => ask_patiently(conn),
                false => conn.call(&ASK),
            };
            match ask(&mut conn) {
                Err(error) => assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{name}"),
                Ok(_) => panic!("{name}: taken for a screen"),
            }
            assert!(ask(&mut conn).is_ok(), "{name}: the next answer");
        }
    }
}

/// Every place of a small answer cut off, left out or replaced, one at a time:
/// an error or a screen of its size, and never a panic.
#[test]
fn a_damaged_answer_in_runs_does_not_end_the_program() {
    let line = small_line();
    assert!(straight(&line) == small());
    for (at, character) in line.char_indices() {
        let (before, from) = line.split_at(at);
        let after = &from[character.len_utf8()..];
        let mut damaged = vec![before.to_owned(), format!("{before}{after}")];
        for other in ["x", "\"", "9", "99999999999", "0", "-", "}", ",", "]", "["] {
            damaged.push(format!("{before}{other}{after}"));
        }
        for line in damaged {
            if let Ok(DaemonResponse::Snapshot { snapshot }) = ASK.read_answer(&line) {
                let Size { columns, rows } = snapshot.size;
                let count = usize::from(columns) * usize::from(rows);
                assert_eq!(snapshot.cells.len(), count, "{line}");
            }
        }
    }
}

/// Text in half of the width, with a new colour every 18 cells.
fn source_code(columns: u16, rows: u16) -> Snapshot {
    let width = usize::from(columns);
    screen(columns, rows, |index| {
        let (row, column) = (index / width, index % width);
        let text = column < width / 2;
        let letter = b"let answer = read(line);  "[(row + column) % 26];
        let colour = match text {
            true => Color::Indexed(1 + ((row + column / 18) % 7) as u8),
            false => Color::Default,
        };
        let character = if text { char::from(letter) } else { ' ' };
        cell(character, colour, Color::Default, CellFlags::NONE)
    })
}

/// Words of four Chinese characters and eight letters, each in another colour,
/// with the cells that a terminal makes of them.
fn chinese(columns: u16, rows: u16) -> Snapshot {
    screen(columns, rows, |index| {
        let word = index / 8;
        let shade = (word % 251) as u8;
        let (character, flags) = match (word % 2, index % 2) {
            (0, 0) => (['終', '端', '畫', '面'][index / 2 % 4], CellFlags::WIDE),
            (0, _) => ('\0', CellFlags::NONE),
            _ => (char::from(b'a' + (index % 26) as u8), CellFlags::NONE),
        };
        let colour = Color::Rgb(shade, 255 - shade, 128);
        cell(character, colour, Color::Default, flags | CellFlags::BOLD)
    })
}

/// Each cell has other colours than the ones beside it.
fn worst(columns: u16, rows: u16) -> Snapshot {
    screen(columns, rows, |index| {
        let shade = (index % 251) as u8;
        cell(
            char::from(b'a' + (index % 26) as u8),
            Color::Rgb(shade, 255 - shade, 128),
            Color::Rgb(128, shade, 255 - shade),
            CellFlags::BOLD,
        )
    })
}

/// Writing and reading a screen in today's form and in runs. Both take turns in
/// one process, so a busy machine slows both; the load is printed beside them.
///
/// cargo test --release --lib measure_the_runs -- --ignored --nocapture
#[test]
#[ignore = "a measurement"]
fn measure_the_runs_of_a_screen() {
    const ROUNDS: usize = 1000;
    for (name, made_up) in [
        ("plain text", plain(200, 60)),
        ("like source code", source_code(200, 60)),
        ("colours with Chinese", chinese(200, 60)),
        ("a new colour in each wide cell", colourful(200, 60)),
        ("the worst case", worst(200, 60)),
        (
            "empty",
            screen(200, 60, |_| empty_snapshot().cells[0].clone()),
        ),
    ] {
        // As `rustermd` makes and writes each of them.
        let today = |screen: &Snapshot| {
            let answer = DaemonResponse::Snapshot {
                snapshot: screen.clone(),
            };
            serde_json::to_vec(&answer).unwrap()
        };
        let in_runs = |screen: &Snapshot| {
            serde_json::to_vec(&DaemonResponse::Runs(RunsScreen::of(screen))).unwrap()
        };
        let (cells, runs) = (today(&made_up), in_runs(&made_up));
        assert!(
            straight(std::str::from_utf8(&runs).unwrap()) == made_up,
            "{name}: another screen"
        );

        let load_before = load();
        let mut times: [Times; 6] = Default::default();
        for round in 0..ROUNDS {
            // Neither of the two always goes first.
            for form in [round % 2, 1 - round % 2] {
                let start = Instant::now();
                let line = match form {
                    0 => today(&made_up),
                    _ => in_runs(&made_up),
                };
                let written = Instant::now();
                let read = straight(std::str::from_utf8(black_box(&line)).unwrap());
                let end = Instant::now();
                black_box(read);
                for (times, time) in
                    times[3 * form..]
                        .iter_mut()
                        .zip([written - start, end - written, end - start])
                {
                    times.0.push(time);
                }
            }
        }
        println!(
            "{name}: {} and {} bytes, load {load_before:.0} to {:.0}",
            cells.len(),
            runs.len(),
            load()
        );
        for (form, times) in ["today", "runs"].iter().zip(times.chunks(3)) {
            for (step, times) in ["write", "read", "both"].iter().zip(times) {
                println!(
                    "  {form:>5}, {step:>5}: median {:.3} ms, 99 % {:.3} ms",
                    times.at(50),
                    times.at(99)
                );
            }
        }
        println!(
            "  runs take {:.1} % of today (median of both)",
            100.0 * times[5].at(50) / times[2].at(50)
        );
    }
}
