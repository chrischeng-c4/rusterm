//! What the UI reads: an immutable picture of the screen, in rusterm's own types.

use std::sync::Arc;

use serde::{Deserialize, Serialize};

/// A color as the program asked for it. The theme resolves it later.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Color {
    /// The default foreground or background of the theme.
    #[default]
    Default,
    /// An entry of the 256 color palette. 0 to 15 are the ANSI colors.
    Indexed(u8),
    Rgb(u8, u8, u8),
}

/// Attributes of one cell.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CellFlags(u8);

impl CellFlags {
    pub const NONE: Self = Self(0);
    pub const BOLD: Self = Self(1);
    pub const UNDERLINE: Self = Self(1 << 1);
    /// Swap the foreground and background when drawing.
    pub const INVERSE: Self = Self(1 << 2);
    /// The character covers this column and the next one.
    pub const WIDE: Self = Self(1 << 3);
    pub const DIM: Self = Self(1 << 4);
    pub const ITALIC: Self = Self(1 << 5);
    pub const STRIKETHROUGH: Self = Self(1 << 6);
    /// The row soft-wrapped onto the following row (`WRAPLINE`).
    pub const WRAPLINE: Self = Self(1 << 7);

    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    pub const fn bits(self) -> u8 {
        self.0
    }

    /// The flags with these bits. Each of the eight has a meaning.
    pub(crate) const fn from_bits(bits: u8) -> Self {
        Self(bits)
    }
}

impl std::ops::BitOr for CellFlags {
    type Output = Self;
    fn bitor(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

impl std::ops::BitOrAssign for CellFlags {
    fn bitor_assign(&mut self, other: Self) {
        self.0 |= other.0;
    }
}

/// Kitty keyboard protocol progressive enhancement flags.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct KeyboardFlags(u8);

impl KeyboardFlags {
    pub const NONE: Self = Self(0);
    /// Bit 1 (1): disambiguate escape codes (e.g. Shift+Enter -> `ESC [ 13 ; 2 u`).
    pub const DISAMBIGUATE: Self = Self(1 << 0);
    /// Bit 2 (2): report event types.
    pub const REPORT_EVENTS: Self = Self(1 << 1);
    /// Bit 3 (4): report alternate keys.
    pub const REPORT_ALTERNATE: Self = Self(1 << 2);
    /// Bit 4 (8): report all keys as escape codes.
    pub const REPORT_ALL_KEYS: Self = Self(1 << 3);
    /// Bit 5 (16): report associated text.
    pub const REPORT_TEXT: Self = Self(1 << 4);
    /// All flags recognized by this terminal.
    pub const SUPPORTED: Self = Self(0b1_1111);

    pub const fn from_bits_truncate(bits: u8) -> Self {
        Self(bits & Self::SUPPORTED.0)
    }

    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    pub const fn bits(self) -> u8 {
        self.0
    }
}

impl std::ops::BitOr for KeyboardFlags {
    type Output = Self;
    fn bitor(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

impl std::ops::BitOrAssign for KeyboardFlags {
    fn bitor_assign(&mut self, other: Self) {
        self.0 |= other.0;
    }
}

impl std::ops::BitAnd for KeyboardFlags {
    type Output = Self;
    fn bitand(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }
}

impl std::ops::Not for KeyboardFlags {
    type Output = Self;
    fn not(self) -> Self {
        Self(!self.0 & Self::SUPPORTED.0)
    }
}

/// One character cell.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cell {
    /// `'\0'` in the second column of a wide character, and in the last column
    /// of a wrapped row whose next wide character did not fit there.
    pub character: char,
    /// Trailing zero-width codepoints (such as variation selector `U+FE0F`,
    /// combining marks, or ZWJ `U+200D`) attached to this cell. `None` for
    /// ordinary single-codepoint cells.
    #[serde(default, skip_serializing_if = "Option::is_none", with = "opt_arc_str")]
    pub extra: Option<Arc<str>>,
    pub foreground: Color,
    pub background: Color,
    pub flags: CellFlags,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum CursorShape {
    #[default]
    Block,
    HollowBlock,
    Bar,
    Underline,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cursor {
    pub column: u16,
    pub row: u16,
    pub shape: CursorShape,
    /// The program asked for a blinking cursor.
    pub blinking: bool,
}

/// The size of a terminal in character cells.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Size {
    pub columns: u16,
    pub rows: u16,
}

/// A cell of the screen or of the history. Line 0 is the oldest line of the
/// history, so a position keeps naming the same text while new output
/// arrives, until the history is full.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Position {
    pub line: usize,
    pub column: u16,
}

/// Which pointer events the program asked the terminal to report.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum MouseMode {
    #[default]
    None,
    /// DEC private mode 1000 (button press & release).
    Click,
    /// DEC private mode 1002 (button press, drag while held, and release).
    Drag,
    /// DEC private mode 1003 (all pointer motion, press, and release).
    Motion,
}

/// One match of a search query across history and screen cells (inclusive).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchMatch {
    pub start: Position,
    pub end: Position,
}

/// What a search compares, and whether case counts: it does when the query
/// has an uppercase character. `None` for a query that matches nothing.
pub(crate) fn search_needle(query: &str) -> Option<(Vec<char>, bool)> {
    let case_sensitive = query.chars().any(char::is_uppercase);
    let mut needle = Vec::new();
    for character in query.chars() {
        fold(character, case_sensitive, &mut needle);
    }
    (!needle.is_empty()).then_some((needle, case_sensitive))
}

/// Adds `character` to `text` as a search compares it.
pub(crate) fn fold(character: char, case_sensitive: bool, text: &mut Vec<char>) {
    if case_sensitive {
        text.push(character);
    } else {
        text.extend(character.to_lowercase());
    }
}

/// One physical row of the grid (history or screen) with wide-char spacers
/// omitted and each character mapped back to its inclusive grid cell span.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LineSpan {
    pub line: usize,
    pub text: String,
    /// Inclusive `(start, end)` cell span for each `char` in `text`.
    pub cells: Vec<(Position, Position)>,
    /// True when this row wrapped onto the following row (`WRAPLINE`).
    pub wrapped: bool,
}

/// A logical line reconstructed across one or more wrapped physical rows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogicalLine {
    pub start_line: usize,
    pub end_line: usize,
    pub text: String,
    /// Inclusive `(start, end)` cell span for each `char` in `text`.
    pub cells: Vec<(Position, Position)>,
}

/// The red, green and blue of the default colors of a terminal.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DefaultColors {
    pub foreground: (u8, u8, u8),
    pub background: (u8, u8, u8),
}

/// How the program in the terminal ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ExitStatus {
    Code(i32),
    Signal(i32),
}

impl ExitStatus {
    pub fn success(self) -> bool {
        self == Self::Code(0)
    }
}

/// One row of a link that a program set with OSC 8.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkRun {
    pub row: u16,
    /// The first and the last column, both included.
    pub start: u16,
    pub end: u16,
    /// The destination, or empty when the link is over a limit.
    pub uri: String,
}

/// The visible screen at one moment.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    pub size: Size,
    /// `columns * rows` cells in row order.
    #[serde(with = "arc_cells")]
    pub cells: Arc<[Cell]>,
    /// `None` when the program hid the cursor or the view is scrolled away
    /// from it.
    pub cursor: Option<Cursor>,
    /// The column and row of the cursor, also when the program hid it: an
    /// input method writes there. `None` when the view is scrolled away.
    pub cursor_cell: Option<(u16, u16)>,
    #[serde(with = "opt_arc_str")]
    pub title: Option<Arc<str>>,
    /// Bells since the start. Compare with the last value seen.
    pub bells: u64,
    pub alternate_screen: bool,
    /// Wrap pasted text in `ESC [ 200 ~` and `ESC [ 201 ~`.
    pub bracketed_paste: bool,
    /// Send arrow keys as `ESC O x` and not `ESC [ x`.
    pub application_cursor: bool,
    /// Which pointer events the program asked to receive.
    pub mouse_mode: MouseMode,
    /// Report mouse events in SGR (`CSI < ... M/m`) format instead of X10.
    pub sgr_mouse: bool,
    /// Convert wheel scrolling into cursor Up/Down keys on the alternate screen (`?1007h`).
    pub alternate_scroll: bool,
    /// Active Kitty keyboard protocol flags (`NONE` when disabled).
    pub keyboard_flags: KeyboardFlags,
    /// Lines that can be scrolled back to.
    pub history: usize,
    /// Lines the view is scrolled up from the bottom.
    pub scroll_offset: usize,
    /// `Some` once the program has ended. Its last output is in `cells`.
    pub exit: Option<ExitStatus>,
    /// The OSC 8 links in view, in row and column order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub links: Vec<LinkRun>,
    /// The rows above the view of the line that wraps into its top row, as
    /// whole rows of cells. A click reads an address from one frame.
    #[serde(default, skip_serializing_if = "no_cells", with = "arc_cells")]
    pub above: Arc<[Cell]>,
    /// The line goes on further up than `above` holds.
    #[serde(default)]
    pub above_cut: bool,
    /// In a view scrolled up: the rest of the line that wraps out of the bottom
    /// row, and the row after it.
    #[serde(default, skip_serializing_if = "no_cells", with = "arc_cells")]
    pub below: Arc<[Cell]>,
}

fn no_cells(cells: &Arc<[Cell]>) -> bool {
    cells.is_empty()
}

impl Snapshot {
    /// A screen that another program sent, so that the rest of the app can rely
    /// on its size.
    ///
    /// One whose cells are not `columns * rows` is an error: nobody can say
    /// what it shows. Of any other, only what does not fit is left out: a link,
    /// or the place of the cursor. A view that is further up than the history
    /// is taken for one at its top.
    pub(crate) fn checked(mut self) -> Result<Self, String> {
        let Size { columns, rows } = self.size;
        let count = usize::from(columns) * usize::from(rows);
        if count == 0 || self.cells.len() != count {
            let cells = self.cells.len();
            return Err(format!(
                "a screen of {columns}x{rows} cannot have {cells} cells"
            ));
        }
        let inside = |column, row| column < columns && row < rows;
        self.links
            .retain(|run| run.start <= run.end && inside(run.end, run.row));
        self.cursor_cell = self
            .cursor_cell
            .filter(|&(column, row)| inside(column, row));
        self.cursor = self
            .cursor
            .filter(|cursor| inside(cursor.column, cursor.row));
        self.scroll_offset = self.scroll_offset.min(self.history);
        Ok(self)
    }

    /// The cells of one row. Panics if `row` is out of range.
    pub fn row(&self, row: u16) -> &[Cell] {
        let columns = usize::from(self.size.columns);
        let start = usize::from(row) * columns;
        &self.cells[start..start + columns]
    }

    /// The characters of one row, without trailing blanks.
    pub fn row_text(&self, row: u16) -> String {
        let mut text = String::new();
        for cell in self.row(row) {
            if cell.character != '\0' {
                text.push(cell.character);
                if let Some(extra) = &cell.extra {
                    text.push_str(extra);
                }
            }
        }
        text.trim_end().to_owned()
    }

    /// True when the last cell of `row` carries the `WRAPLINE` flag, meaning
    /// this physical row soft-wrapped onto `row + 1`.
    pub fn row_wrapped(&self, row: u16) -> bool {
        self.row(row)
            .last()
            .is_some_and(|cell| cell.flags.contains(CellFlags::WRAPLINE))
    }

    /// The visible screen as lines of text.
    pub fn text(&self) -> String {
        let rows: Vec<String> = (0..self.size.rows).map(|row| self.row_text(row)).collect();
        rows.join("\n")
    }
}

mod arc_cells {
    use std::sync::Arc;

    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    use super::Cell;

    pub fn serialize<S: Serializer>(cells: &Arc<[Cell]>, serializer: S) -> Result<S::Ok, S::Error> {
        cells.as_ref().serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Arc<[Cell]>, D::Error> {
        let vec = Vec::<Cell>::deserialize(deserializer)?;
        Ok(vec.into())
    }
}

mod opt_arc_str {
    use std::sync::Arc;

    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<S: Serializer>(
        text: &Option<Arc<str>>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        text.as_deref().serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<Arc<str>>, D::Error> {
        let text = Option::<String>::deserialize(deserializer)?;
        Ok(text.map(Into::into))
    }
}
