//! The shorter form of the screen between `rustermd` and the window (#335).
//! Cells beside each other with the same colours and style are one run. The
//! form is told in docs/window-and-rustermd.md.

use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::terminal::{Cell, CellFlags, Color, Size, Snapshot};

/// The name of the form in the question for a screen.
pub(crate) const RUNS: &str = "runs";

/// The run is blanks, which are not in the text.
const BLANKS: u32 = 1 << 8;
/// The run is wide characters without the second cell that belongs to them.
const ALONE: u32 = 1 << 9;
/// So many blanks are shorter as a run of their own than in the text.
const FEW: usize = 16;

/// The most columns and rows that the terminal makes.
const MOST_SIDE: u16 = 1000;
/// The most rows that are read above or below the view. The terminal sends at
/// most 65.
const MOST_OUTSIDE_ROWS: usize = 128;

/// The number of a colour that is given in full, without its parts.
const IN_FULL: u32 = 1 << 24;

/// How many, the foreground, the background and the style.
type Run = (u32, u32, u32, u32);

/// A screen with its cells as runs, as it is sent.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct RunsScreen {
    /// The screen as in today's form, but without any cells.
    snapshot: Snapshot,
    cells: Runs,
    #[serde(default, skip_serializing_if = "Runs::is_empty")]
    above: Runs,
    #[serde(default, skip_serializing_if = "Runs::is_empty")]
    below: Runs,
}

/// Cells as runs.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct Runs {
    /// The characters of all runs but those of blanks.
    text: String,
    runs: Vec<Run>,
    /// What belongs to the character of a cell, with the place of the cell.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    marks: Vec<(u32, String)>,
}

fn number_of(colour: Color) -> u32 {
    match colour {
        Color::Default => 0,
        Color::Indexed(index) => 1 + u32::from(index),
        Color::Rgb(r, g, b) => IN_FULL | u32::from_be_bytes([0, r, g, b]),
    }
}

fn colour_of(number: u32) -> Result<Color, String> {
    match number {
        0 => Ok(Color::Default),
        1..=256 => Ok(Color::Indexed((number - 1) as u8)),
        IN_FULL..=0x1ff_ffff => {
            let [_, r, g, b] = number.to_be_bytes();
            Ok(Color::Rgb(r, g, b))
        }
        _ => Err(format!("no colour {number}")),
    }
}

fn same_style(one: &Cell, other: &Cell) -> bool {
    (one.foreground, one.background, one.flags) == (other.foreground, other.background, other.flags)
}

/// The flags of the second cell of a wide character.
fn second_flags(first: CellFlags) -> CellFlags {
    CellFlags::from_bits(first.bits() & !CellFlags::WIDE.bits())
}

/// Whether these begin with a wide character and the cell that the terminal puts
/// after it: nothing in it but the colours and the other flags of the first.
fn is_pair(cells: &[Cell]) -> bool {
    let [first, second, ..] = cells else {
        return false;
    };
    first.flags.contains(CellFlags::WIDE)
        && second.character == '\0'
        && second.extra.is_none()
        && second.flags == second_flags(first.flags)
        && (second.foreground, second.background) == (first.foreground, first.background)
}

impl Runs {
    fn is_empty(&self) -> bool {
        self.runs.is_empty()
    }

    fn of(cells: &[Cell]) -> Self {
        let mut out = Self {
            text: String::with_capacity(cells.len()),
            ..Self::default()
        };
        for (at, cell) in cells.iter().enumerate() {
            // A new field of a cell has to be sent here too.
            let Cell {
                character: _,
                extra,
                foreground: _,
                background: _,
                flags: _,
            } = cell;
            if let Some(extra) = extra {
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
                let mut pairs = 0;
                for pair in rest.chunks(2) {
                    if !is_pair(pair) || !same_style(first, &pair[0]) {
                        break;
                    }
                    out.text.push(pair[0].character);
                    pairs += 1;
                }
                (pairs, 2 * pairs, 0)
            } else {
                // Up to another style, to a pair, or to enough blanks for a run.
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

    /// How many cells the runs give, when that is at most `most`. The adding
    /// stops at the first run that goes over.
    fn count(&self, most: usize) -> Result<usize, String> {
        let wide = u32::from(CellFlags::WIDE.bits());
        let mut sum = 0usize;
        for &(count, _, _, style) in &self.runs {
            let pairs = style & (wide | ALONE | BLANKS) == wide;
            // Only wide characters stand alone, and blanks never do.
            let alone = style & ALONE != 0 && (style & wide == 0 || style & BLANKS != 0);
            if count == 0 || style >= ALONE << 1 || alone {
                return Err(format!("no run [{count}, _, _, {style}]"));
            }
            sum = usize::try_from(count)
                .ok()
                .and_then(|count| count.checked_mul(if pairs { 2 } else { 1 }))
                .and_then(|count| sum.checked_add(count))
                .filter(|&sum| sum <= most)
                .ok_or_else(|| format!("more than {most} cells"))?;
        }
        Ok(sum)
    }

    /// The cells, of which there are `count`: see [`Self::count`].
    fn into_cells(self, count: usize) -> Result<Arc<[Cell]>, String> {
        let mut cells = Vec::with_capacity(count);
        let mut text = self.text.chars();
        let short = || "less text than the runs need".to_owned();
        for (count, foreground, background, style) in self.runs {
            let count = count as usize;
            let (foreground, background) = (colour_of(foreground)?, colour_of(background)?);
            let flags = CellFlags::from_bits(style as u8);
            let cell = |character, flags| Cell {
                character,
                extra: None,
                foreground,
                background,
                flags,
            };
            if style & BLANKS != 0 {
                cells.resize(cells.len() + count, cell(' ', flags));
            } else if flags.contains(CellFlags::WIDE) && style & ALONE == 0 {
                for _ in 0..count {
                    cells.push(cell(text.next().ok_or_else(short)?, flags));
                    cells.push(cell('\0', second_flags(flags)));
                }
            } else {
                for _ in 0..count {
                    cells.push(cell(text.next().ok_or_else(short)?, flags));
                }
            }
        }
        if text.next().is_some() {
            return Err("more text than the runs need".into());
        }
        for (at, mark) in self.marks {
            let cell = cells.get_mut(at as usize).ok_or("a mark outside")?;
            cell.extra = Some(mark.into());
        }
        Ok(cells.into())
    }

    /// Whole rows above or below the view.
    fn into_rows(self, columns: usize) -> Result<Arc<[Cell]>, String> {
        let count = self.count(columns * MOST_OUTSIDE_ROWS)?;
        if count % columns != 0 {
            return Err(format!("{count} cells are not rows of {columns}"));
        }
        self.into_cells(count)
    }
}

impl RunsScreen {
    /// The screen of an answer that was read field by field.
    pub(super) fn from_parts(snapshot: Snapshot, cells: Runs, above: Runs, below: Runs) -> Self {
        Self {
            snapshot,
            cells,
            above,
            below,
        }
    }

    pub(crate) fn of(screen: &Snapshot) -> Self {
        Self {
            // Every other field goes along as it is, a later one too.
            snapshot: Snapshot {
                cells: Arc::new([]),
                above: Arc::new([]),
                below: Arc::new([]),
                ..screen.clone()
            },
            cells: Runs::of(&screen.cells),
            above: Runs::of(&screen.above),
            below: Runs::of(&screen.below),
        }
    }

    /// The screen, checked as every screen is ([`Snapshot::checked`]).
    ///
    /// A short line can name a very large screen, so the size and the number of
    /// the cells are checked before a cell is made.
    pub(crate) fn into_snapshot(self) -> Result<Snapshot, String> {
        let mut screen = self.snapshot;
        let Size { columns, rows } = screen.size;
        let side = 1..=MOST_SIDE;
        if !side.contains(&columns) || !side.contains(&rows) {
            return Err(format!("no screen is {columns}x{rows}"));
        }
        if !(screen.cells.is_empty() && screen.above.is_empty() && screen.below.is_empty()) {
            return Err("cells beside the runs".into());
        }
        let columns = usize::from(columns);
        let count = columns * usize::from(rows);
        let sum = self.cells.count(count)?;
        if sum != count {
            return Err(format!("{sum} cells and not {count}"));
        }
        screen.cells = self.cells.into_cells(count)?;
        screen.above = self.above.into_rows(columns)?;
        screen.below = self.below.into_rows(columns)?;
        screen.checked()
    }
}
