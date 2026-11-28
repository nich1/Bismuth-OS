//! A fixed-width font for the printable ASCII characters, 0x20 to 0x7E,
//! and a replacement shape for every other character.
//!
//! The shapes are in `glyphs.rs`, drawn for this project as rows of `#`
//! and `.`, eight glyphs side by side in each block. They are turned into
//! bits by the `const` code below while the library is compiled, and a
//! sheet with a row of the wrong length, a character other than `#`, `.`
//! or the single space between glyphs, stops the build.
//!
//! # Metrics
//!
//! A cell is [`CELL_WIDTH`] by [`CELL_HEIGHT`] pixels, rows numbered from
//! the top and columns from the left:
//!
//! - rows 0 and 1 are empty, so lines of text stay apart;
//! - capitals, digits and the ascenders of `b d f h k l` start at row
//!   [`CAP_TOP`]; the lowercase body starts at row [`X_HEIGHT_TOP`];
//! - row [`BASELINE`] is the last row of a capital; every shape but the
//!   space has ink on it except `" # ' * + - < = > ^ ~` and the
//!   backquote, which end above it, and `_`, which lies below it;
//! - only these go below it, no lower than row 15: the descenders of
//!   `g j p q y`, the tails of `, ;`, the brackets `( ) [ ] { }`, the
//!   slashes `/ \`, the bar `|` and the underscore `_`;
//! - column 0 is empty, so neighbouring cells never touch, except for `_`,
//!   which fills its row so that underscores join;
//! - strokes are one pixel thick, but some joins and points are two
//!   pixels wide, among them the apexes of `A` and `^`, the crossing of
//!   `x`, the head of `1` and the top of `l`; the only 2 by 2 squares of
//!   ink are the dots of `! . , : ; ?` and `%`, the centres of `M` and
//!   `W`, the corners where `N`'s diagonal meets its stems, the points of
//!   `V v { }`, and the 2 by 3 crossing of `X` and dot inside `0`, which
//!   tells it from `O`.

use crate::glyphs::SHEET;

/// The width of a character cell in pixels.
pub const CELL_WIDTH: u32 = 8;

/// The height of a character cell in pixels.
pub const CELL_HEIGHT: u32 = 16;

/// The row capitals and ascenders start at.
pub const CAP_TOP: u32 = 2;

/// The row the lowercase body starts at.
pub const X_HEIGHT_TOP: u32 = 6;

/// The last row of a capital: the baseline letters and digits stand on.
pub const BASELINE: u32 = 12;

/// The first character the font has a shape for, the space.
pub const FIRST: char = ' ';

/// The last character the font has a shape for, the tilde.
pub const LAST: char = '~';

/// Shapes in the sheet: one per printable ASCII character, then the
/// replacement shape.
const COUNT: usize = 96;

/// One character's shape: sixteen rows of eight pixels, the leftmost pixel
/// in the top bit of its row's byte.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Glyph {
    rows: [u8; CELL_HEIGHT as usize],
}

impl Glyph {
    /// The pixels of `row` (0 at the top), leftmost in bit 7; a row past
    /// the cell is empty.
    pub fn row(&self, row: u32) -> u8 {
        usize::try_from(row)
            .ok()
            .and_then(|row| self.rows.get(row))
            .copied()
            .unwrap_or(0)
    }

    /// Whether the pixel at `column`, `row` is ink; outside the cell it
    /// is not.
    pub fn ink(&self, column: u32, row: u32) -> bool {
        column < CELL_WIDTH && self.row(row) & (0x80 >> column) != 0
    }

    /// The sixteen rows, top first.
    pub fn rows(&self) -> &[u8; CELL_HEIGHT as usize] {
        &self.rows
    }
}

/// The shape for `character`: its own for 0x20 to 0x7E, the replacement
/// shape for anything else, control characters and DEL included.
pub fn glyph(character: char) -> &'static Glyph {
    if (FIRST..=LAST).contains(&character) {
        let index = u32::from(character).saturating_sub(u32::from(FIRST));
        if let Some(glyph) = usize::try_from(index).ok().and_then(|i| GLYPHS.get(i)) {
            return glyph;
        }
    }
    replacement()
}

/// The shape drawn for a character the font has no shape for: a filled
/// cell with a question mark cut out of it.
pub fn replacement() -> &'static Glyph {
    &REPLACEMENT
}

static GLYPHS: [Glyph; COUNT] = parse(&SHEET);

static REPLACEMENT: Glyph = parse(&SHEET)[COUNT - 1];

// The sheet must be well formed; a mistake in it stops the build here.
const _: () = assert!(
    well_formed(&SHEET),
    "the font sheet in glyphs.rs is malformed"
);

/// Glyphs side by side in one block of the sheet.
const PER_BLOCK: usize = 8;

/// Characters in one row of a block: eight glyphs and the seven spaces
/// between them.
const ROW_LENGTH: usize = PER_BLOCK * 9 - 1;

const BLOCKS: usize = COUNT / PER_BLOCK;

// The two functions below run only in `const` items, while the library is
// compiled. An index out of range or an overflow there is a compile error,
// not a panic at run time, so the lints against indexing and arithmetic
// are allowed in them alone.

/// Whether every row of every block is eight groups of eight `#` or `.`
/// with one space between groups.
#[allow(clippy::indexing_slicing, clippy::arithmetic_side_effects)]
const fn well_formed(sheet: &[[&str; CELL_HEIGHT as usize]; BLOCKS]) -> bool {
    let mut block = 0;
    while block < BLOCKS {
        let mut row = 0;
        while row < CELL_HEIGHT as usize {
            let line = sheet[block][row].as_bytes();
            if line.len() != ROW_LENGTH {
                return false;
            }
            let mut i = 0;
            while i < ROW_LENGTH {
                let ok = if i % 9 == 8 {
                    line[i] == b' '
                } else {
                    line[i] == b'#' || line[i] == b'.'
                };
                if !ok {
                    return false;
                }
                i += 1;
            }
            row += 1;
        }
        block += 1;
    }
    true
}

/// The glyphs of the sheet, in order: `#` is a set bit.
#[allow(clippy::indexing_slicing, clippy::arithmetic_side_effects)]
const fn parse(sheet: &[[&str; CELL_HEIGHT as usize]; BLOCKS]) -> [Glyph; COUNT] {
    let mut glyphs = [Glyph {
        rows: [0; CELL_HEIGHT as usize],
    }; COUNT];
    let mut block = 0;
    while block < BLOCKS {
        let mut row = 0;
        while row < CELL_HEIGHT as usize {
            let line = sheet[block][row].as_bytes();
            let mut slot = 0;
            while slot < PER_BLOCK {
                let mut bits = 0u8;
                let mut column = 0;
                while column < CELL_WIDTH as usize {
                    bits <<= 1;
                    if line[slot * 9 + column] == b'#' {
                        bits |= 1;
                    }
                    column += 1;
                }
                glyphs[block * PER_BLOCK + slot].rows[row] = bits;
                slot += 1;
            }
            row += 1;
        }
        block += 1;
    }
    glyphs
}
