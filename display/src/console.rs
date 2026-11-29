//! A text console on a surface.
//!
//! The surface is cut into a grid of character cells, each the font's
//! cell times the console's scale, from the top left corner; whatever is
//! left at the right and bottom edges, less than one cell, belongs to no
//! cell and is only ever cleared. A cursor names the cell the next
//! character goes in.
//!
//! The console keeps what each cell shows in bytes the caller lends, one
//! a cell ([`covered`] says how many of the surface's cells they hold), and
//! never reads the surface: what it draws comes from those bytes and the
//! font. A frame buffer is slow to read, and on real hardware, where its
//! mapping is uncached, every read waits for the device.
//!
//! What each character does:
//!
//! - `\n` moves the cursor to the start of the next line, `\r` to the
//!   start of its own line, and `\t` to the next column that is a
//!   multiple of 8, or to the right edge if there is none; none of them
//!   draws anything;
//! - every other character draws one cell and moves the cursor one column
//!   right: the printable ASCII characters their own shapes, and every
//!   other one (the rest of the control characters, DEL, and every
//!   character outside ASCII) the replacement shape, once per `char`, so
//!   a character that takes several bytes in UTF-8 still takes one cell;
//! - a character drawn after the last column first moves the cursor to the
//!   start of the next line. The cursor may stay just past the last column
//!   until then, so a line that exactly fills the width followed by `\n`
//!   does not leave an empty line;
//! - moving to the next line from the bottom line scrolls the grid up one
//!   cell row and clears the new bottom row to the background.
//!
//! A scroll moves the rows in the lent bytes and draws only the cells
//! whose character changed: a cell that shows the same character after
//! the scroll as before is not drawn again. So a scroll writes at most
//! every cell once and reads nothing from the surface; between lines of
//! text that start alike, or end in blank cells, it writes much less.
//! Drawing a character into a cell that already shows it draws nothing
//! either.
//!
//! The console knows what a cell shows only once it has drawn or cleared
//! it. A scroll that moves a cell it has never drawn, on a console never
//! cleared, draws that cell as the background, where reading the surface
//! would have moved whatever was there.

use core::fmt;

use crate::font::{self, CELL_HEIGHT, CELL_WIDTH};
use crate::{Colour, Error, Surface};

/// Columns between tab stops.
pub const TAB_WIDTH: u32 = 8;

/// What a cell holds when the console has not drawn or cleared it.
const UNKNOWN: u8 = 0;
/// What a blank cell holds: a space, whose shape has no ink.
const BLANK: u8 = b' ';
/// What a cell holds for any character without a shape of its own: DEL,
/// which the font draws as the replacement.
const REPLACEMENT: u8 = 0x7F;

/// The columns and rows of a surface of `columns` by `rows` cells that a
/// grid of `cells` bytes covers: every column and as many whole rows as fit,
/// or, when one row of the surface is more than the grid holds, as many
/// columns of the top row as it does.
pub fn covered(columns: u32, rows: u32, cells: usize) -> (u32, u32) {
    let held = u32::try_from(cells).unwrap_or(u32::MAX);
    let columns = columns.min(held);
    let rows = rows.min(held.checked_div(columns).unwrap_or(0));
    (columns, rows)
}

/// What a cell holds for `character`, which is not a control character
/// the console acts on.
fn code(character: char) -> u8 {
    match u8::try_from(character) {
        Ok(byte) if (font::FIRST..=font::LAST).contains(&character) => byte,
        _ => REPLACEMENT,
    }
}

/// A grid of character cells on a [`Surface`].
#[derive(Debug)]
pub struct Console<'a> {
    surface: Surface<'a>,
    /// What each covered cell shows, a row of `columns` after another.
    cells: &'a mut [u8],
    scale: u32,
    cell_width: u32,
    cell_height: u32,
    columns: u32,
    rows: u32,
    column: u32,
    row: u32,
    foreground: Colour,
    background: Colour,
}

impl<'a> Console<'a> {
    /// A console on the part of `surface` the grid `cells` covers (see
    /// [`covered`]), with cells `scale` times the font's size, the cursor
    /// at the top left, drawing `foreground` on `background`. The surface
    /// is not cleared; call [`Console::clear`] for that. Refuses a scale of
    /// zero, a surface smaller than one cell, and a grid of no cells.
    pub fn new(
        surface: Surface<'a>,
        cells: &'a mut [u8],
        scale: u32,
        foreground: Colour,
        background: Colour,
    ) -> Result<Console<'a>, Error> {
        if scale == 0 {
            return Err(Error::ZeroScale);
        }
        let cell_width = CELL_WIDTH
            .checked_mul(scale)
            .ok_or(Error::SurfaceTooSmall)?;
        let cell_height = CELL_HEIGHT
            .checked_mul(scale)
            .ok_or(Error::SurfaceTooSmall)?;
        let columns = surface.width().checked_div(cell_width).unwrap_or(0);
        let rows = surface.height().checked_div(cell_height).unwrap_or(0);
        if columns == 0 || rows == 0 {
            return Err(Error::SurfaceTooSmall);
        }
        let (columns, rows) = covered(columns, rows, cells.len());
        if columns == 0 || rows == 0 {
            return Err(Error::NoCells);
        }
        cells.fill(UNKNOWN);
        Ok(Console {
            surface,
            cells,
            scale,
            cell_width,
            cell_height,
            columns,
            rows,
            column: 0,
            row: 0,
            foreground,
            background,
        })
    }

    /// Cells in a line.
    pub fn columns(&self) -> u32 {
        self.columns
    }

    /// Lines of cells.
    pub fn rows(&self) -> u32 {
        self.rows
    }

    /// The cursor as (column, row). The column is [`Console::columns`]
    /// when the last character filled the line.
    pub fn cursor(&self) -> (u32, u32) {
        (self.column, self.row)
    }

    /// The surface drawn on, to read its pixels.
    #[cfg(any(test, feature = "read-back"))]
    pub fn surface(&self) -> &Surface<'a> {
        &self.surface
    }

    /// The surface, for a test to change pixels behind the console's back.
    #[cfg(test)]
    pub(crate) fn surface_mut(&mut self) -> &mut Surface<'a> {
        &mut self.surface
    }

    /// The surface, given back.
    #[cfg(any(test, feature = "read-back"))]
    pub fn into_surface(self) -> Surface<'a> {
        self.surface
    }

    /// Fills the whole surface with the background, the edges that are in
    /// no cell included, and puts the cursor at the top left.
    pub fn clear(&mut self) {
        self.surface.clear(self.background);
        self.cells.fill(BLANK);
        self.column = 0;
        self.row = 0;
    }

    /// Writes one character, as the module documentation says.
    pub fn write_char(&mut self, character: char) {
        match character {
            '\n' => {
                self.column = 0;
                self.next_line();
            }
            '\r' => self.column = 0,
            '\t' => {
                let stop = (self.column / TAB_WIDTH)
                    .saturating_add(1)
                    .saturating_mul(TAB_WIDTH);
                self.column = stop.min(self.columns);
            }
            other => {
                if self.column >= self.columns {
                    self.column = 0;
                    self.next_line();
                }
                self.put(self.column, self.row, code(other));
                self.column = self.column.saturating_add(1);
            }
        }
    }

    /// The index in the grid of the cell at `column`, `row`.
    fn index(&self, column: u32, row: u32) -> Option<usize> {
        let at = row.checked_mul(self.columns)?.checked_add(column)?;
        usize::try_from(at).ok()
    }

    /// What the grid holds for the cell at `column`, `row`.
    fn cell(&self, column: u32, row: u32) -> Option<u8> {
        self.cells.get(self.index(column, row)?).copied()
    }

    /// Shows `code` in the cell at `column`, `row`: draws it, unless the
    /// cell shows it already, and keeps it in the grid.
    fn put(&mut self, column: u32, row: u32, code: u8) {
        let Some(index) = self.index(column, row) else {
            return;
        };
        let Some(slot) = self.cells.get_mut(index) else {
            return;
        };
        if *slot == code {
            return;
        }
        *slot = code;
        // Both products are inside the surface: the grid fits in it.
        self.surface.draw_glyph(
            column.saturating_mul(self.cell_width),
            row.saturating_mul(self.cell_height),
            font::glyph(char::from(code)),
            self.scale,
            self.foreground,
            self.background,
        );
    }

    /// Moves the cursor down a line, scrolling at the bottom.
    fn next_line(&mut self) {
        if self.row.saturating_add(1) < self.rows {
            self.row = self.row.saturating_add(1);
        } else {
            self.scroll();
        }
    }

    /// Moves every row of the grid up one and blanks the bottom one,
    /// drawing only the cells whose character changes. Row by row from the
    /// top, so a row is read before anything is written over it.
    fn scroll(&mut self) {
        let last = self.rows.saturating_sub(1);
        for row in 0..last {
            for column in 0..self.columns {
                let below = self.cell(column, row.saturating_add(1));
                let code = match below {
                    Some(UNKNOWN) | None => BLANK,
                    Some(code) => code,
                };
                self.put(column, row, code);
            }
        }
        for column in 0..self.columns {
            self.put(column, last, BLANK);
        }
    }
}

impl fmt::Write for Console<'_> {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        for character in text.chars() {
            self.write_char(character);
        }
        Ok(())
    }

    fn write_char(&mut self, character: char) -> fmt::Result {
        Console::write_char(self, character);
        Ok(())
    }
}
