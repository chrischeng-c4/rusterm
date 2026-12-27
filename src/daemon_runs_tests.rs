//! What a shorter form of the screen would save (#335). Nothing of this is in
//! the app: it is the measurement that decides whether the form is built.
//!
//! Cells beside each other with the same style are one run. A run has the number
//! of its characters, the two colours and the style as numbers, and the
//! characters of all runs are one text. A run of blanks has no text, and a wide
//! character stands for its two cells.

use serde::{Deserialize, Serialize};

use super::*;

/// The run is blanks, which are not in the text.
const BLANKS: u32 = 1 << 8;
/// The cells are wide characters without the second cell that belongs to them.
const ALONE: u32 = 1 << 9;
/// So many blanks are shorter as a run of their own than in the text.
const FEW: usize = 16;

/// How many characters, the foreground, the background, and the style.
type Run = (u32, u32, u32, u32);

#[derive(Default, Serialize, Deserialize)]
struct Runs {
    text: String,
    runs: Vec<Run>,
    /// What belongs to the character of a cell, with the place of the cell.
    marks: Vec<(u32, String)>,
}

/// The answer: the screen with its fields as today, but without its cells.
#[derive(Serialize, Deserialize)]
struct InRuns<'a> {
    kind: &'a str,
    snapshot: Snapshot,
    cells: Runs,
}

fn number_of(colour: Color) -> u32 {
    match colour {
        Color::Default => 0,
        Color::Indexed(index) => 1 + u32::from(index),
        Color::Rgb(r, g, b) => 1 << 24 | u32::from_be_bytes([0, r, g, b]),
    }
}

fn colour_of(number: u32) -> Result<Color, String> {
    match number {
        0 => Ok(Color::Default),
        1..=256 => Ok(Color::Indexed((number - 1) as u8)),
        0x100_0000..=0x1ff_ffff => {
            let [_, r, g, b] = number.to_be_bytes();
            Ok(Color::Rgb(r, g, b))
        }
        _ => Err(format!("no colour {number}")),
    }
}

fn same_style(one: &Cell, other: &Cell) -> bool {
    (one.foreground, one.background, one.flags) == (other.foreground, other.background, other.flags)
}

/// The cell after a wide one is only the rest of its character.
fn is_pair(cells: &[Cell]) -> bool {
    let [first, second, ..] = cells else {
        return false;
    };
    second.character == '\0'
        && second.extra.is_none()
        && first.flags.bits() == second.flags.bits() | CellFlags::WIDE.bits()
        && first.flags != second.flags
        && (first.foreground, first.background) == (second.foreground, second.background)
}

fn in_runs(cells: &[Cell]) -> Runs {
    let mut out = Runs {
        text: String::with_capacity(cells.len()),
        ..Runs::default()
    };
    for (at, cell) in cells.iter().enumerate() {
        if let Some(extra) = &cell.extra {
            out.marks.push((at as u32, extra.to_string()));
        }
    }
    let mut rest = cells;
    while let Some(first) = rest.first() {
        let blanks = rest
            .iter()
            .take_while(|cell| cell.character == ' ' && same_style(first, cell))
            .count();
        let wide = first.flags.contains(CellFlags::WIDE);
        let (count, cells, kind) = if blanks >= FEW {
            (blanks, blanks, BLANKS)
        } else if is_pair(rest) {
            let pairs = rest
                .chunks(2)
                .take_while(|pair| is_pair(pair) && same_style(first, &pair[0]))
                .map(|pair| out.text.push(pair[0].character))
                .count();
            (pairs, 2 * pairs, 0)
        } else {
            let (mut end, mut blanks) = (0, 0);
            while blanks < FEW
                && rest.get(end).is_some_and(|cell| same_style(first, cell))
                && !(wide && is_pair(&rest[end..]))
            {
                let blank = rest[end].character == ' ';
                blanks = if blank { blanks + 1 } else { 0 };
                end += 1;
            }
            if blanks == FEW {
                end -= FEW;
            }
            out.text
                .extend(rest[..end].iter().map(|cell| cell.character));
            (end, end, if wide { ALONE } else { 0 })
        };
        out.runs.push((
            count as u32,
            number_of(first.foreground),
            number_of(first.background),
            u32::from(first.flags.bits()) | kind,
        ));
        rest = &rest[cells..];
    }
    out
}

/// The cells of a screen with so many of them.
fn from_runs(sent: Runs, expected: usize, flags: &[CellFlags]) -> Result<Arc<[Cell]>, String> {
    let wide = u32::from(CellFlags::WIDE.bits());
    let pairs = |style: u32| style & (wide | ALONE | BLANKS) == wide;
    let sum = sent.runs.iter().try_fold(0usize, |sum, run| {
        sum.checked_add(run.0 as usize * if pairs(run.3) { 2 } else { 1 })
    });
    if sum != Some(expected) {
        return Err(format!("{sum:?} cells and not {expected}"));
    }
    let mut cells = Vec::with_capacity(expected);
    let mut text = sent.text.chars();
    for (count, foreground, background, style) in sent.runs {
        let count = count as usize;
        let style_flags = flags[style as usize & 0xff];
        let cell = |character, flags| Cell {
            character,
            extra: None,
            foreground: Color::Default,
            background: Color::Default,
            flags,
        };
        let (front, back) = (colour_of(foreground)?, colour_of(background)?);
        let cell = |character, flags| Cell {
            foreground: front,
            background: back,
            ..cell(character, flags)
        };
        let before = cells.len();
        if style & BLANKS != 0 {
            cells.resize(before + count, cell(' ', style_flags));
        } else if pairs(style) {
            let second = cell('\0', flags[(style & !wide) as usize & 0xff]);
            for character in text.by_ref().take(count) {
                cells.push(cell(character, style_flags));
                cells.push(second.clone());
            }
        } else {
            cells.extend(
                text.by_ref()
                    .take(count)
                    .map(|character| cell(character, style_flags)),
            );
        }
    }
    if cells.len() != expected || text.next().is_some() {
        return Err("the text does not fit the runs".into());
    }
    for (at, mark) in sent.marks {
        let cell = cells.get_mut(at as usize).ok_or("a mark outside")?;
        cell.extra = Some(mark.into());
    }
    Ok(cells.into())
}

fn write_runs(screen: &Snapshot) -> Vec<u8> {
    let answer = InRuns {
        kind: "runs",
        snapshot: Snapshot {
            cells: Arc::new([]),
            ..screen.clone()
        },
        cells: in_runs(&screen.cells),
    };
    serde_json::to_vec(&answer).unwrap()
}

fn read_runs(line: &[u8], flags: &[CellFlags]) -> Snapshot {
    let line = std::str::from_utf8(line).unwrap();
    let mut answer: InRuns = serde_json::from_str(line).unwrap();
    let Size { columns, rows } = answer.snapshot.size;
    let count = usize::from(columns) * usize::from(rows);
    answer.snapshot.cells = from_runs(answer.cells, count, flags).unwrap();
    answer.snapshot.checked().unwrap()
}

/// Every value that the flags can have. The app would make them from the number.
fn all_flags() -> Vec<CellFlags> {
    (0..=255u8)
        .map(|bits| serde_json::from_str(&bits.to_string()).unwrap())
        .collect()
}

/// Text in half of the width, with a new colour every 18 cells.
fn source_code(columns: u16, rows: u16) -> Snapshot {
    let width = usize::from(columns);
    screen(columns, rows, |index| {
        let (row, column) = (index / width, index % width);
        let text = column < width / 2;
        let letter = b"let answer = read(line);  "[(row + column) % 26];
        Cell {
            character: if text { char::from(letter) } else { ' ' },
            extra: None,
            foreground: match text {
                true => Color::Indexed(1 + ((row + column / 18) % 7) as u8),
                false => Color::Default,
            },
            background: Color::Default,
            flags: CellFlags::NONE,
        }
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
        Cell {
            character,
            extra: None,
            foreground: Color::Rgb(shade, 255 - shade, 128),
            background: Color::Default,
            flags: flags | CellFlags::BOLD,
        }
    })
}

/// Each cell has other colours than the ones beside it.
fn worst(columns: u16, rows: u16) -> Snapshot {
    screen(columns, rows, |index| {
        let shade = (index % 251) as u8;
        Cell {
            character: char::from(b'a' + (index % 26) as u8),
            extra: None,
            foreground: Color::Rgb(shade, 255 - shade, 128),
            background: Color::Rgb(128, shade, 255 - shade),
            flags: CellFlags::BOLD,
        }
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
    let flags = all_flags();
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
        let today = DaemonResponse::Snapshot {
            snapshot: made_up.clone(),
        };
        let (cells, runs) = (serde_json::to_vec(&today).unwrap(), write_runs(&made_up));
        assert!(
            read_runs(&runs, &flags) == made_up,
            "{name}: another screen"
        );

        let load_before = load();
        let mut times: [Times; 6] = Default::default();
        for round in 0..ROUNDS {
            // Neither of the two always goes first.
            for form in [round % 2, 1 - round % 2] {
                let start = Instant::now();
                let line = match form {
                    0 => serde_json::to_vec(&today).unwrap(),
                    _ => write_runs(&made_up),
                };
                let written = Instant::now();
                let read = match form {
                    0 => straight(std::str::from_utf8(black_box(&line)).unwrap()),
                    _ => read_runs(black_box(&line), &flags),
                };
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
