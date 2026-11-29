//! The console as it was before it kept a grid of cells, as a reference.
//!
//! Only in the library's tests and with the `read-back` feature, which the
//! kernel does not turn on.

use crate::font::{self, CELL_HEIGHT, CELL_WIDTH};
use crate::{Colour, Error, Rect, Surface};

/// A console that keeps nothing but its cursor: each character drawn as it
/// comes, one filled square for each pixel of its glyph, and a scroll that
/// reads the surface and moves the pixels of the cells' rectangle up one
/// cell row (`Surface::scroll_up`). Its cells cover the whole surface, as
/// the console's did before it kept a grid.
///
/// It is the picture the screen scenarios of the boot test, and the
/// display library's own comparison tests, hold [`crate::Console`] to. So
/// it must not share code with what it checks: not the console's grid or
/// scroll, and not [`Surface::draw_glyph`]. A mistake in code both used
/// would be in both pictures, and the comparison would pass. It shares
/// only the font's shapes and the surface's fills.
#[derive(Debug)]
pub struct ReadingConsole<'a> {
    surface: Surface<'a>,
    scale: u32,
    columns: u32,
    rows: u32,
    column: u32,
    row: u32,
    foreground: Colour,
    background: Colour,
}

impl<'a> ReadingConsole<'a> {
    /// A reading console on all of `surface`, with cells `scale` times the
    /// font's size, the cursor at the top left, drawing `foreground` on
    /// `background`. Refuses a scale of zero and a surface smaller than
    /// one cell.
    pub fn new(
        surface: Surface<'a>,
        scale: u32,
        foreground: Colour,
        background: Colour,
    ) -> Result<ReadingConsole<'a>, Error> {
        if scale == 0 {
            return Err(Error::ZeroScale);
        }
        let width = CELL_WIDTH.saturating_mul(scale);
        let height = CELL_HEIGHT.saturating_mul(scale);
        let columns = surface.width().checked_div(width).unwrap_or(0);
        let rows = surface.height().checked_div(height).unwrap_or(0);
        if columns == 0 || rows == 0 {
            return Err(Error::SurfaceTooSmall);
        }
        Ok(ReadingConsole {
            surface,
            scale,
            columns,
            rows,
            column: 0,
            row: 0,
            foreground,
            background,
        })
    }

    /// Cells in a line and lines of cells.
    pub fn size(&self) -> (u32, u32) {
        (self.columns, self.rows)
    }

    /// The cursor as (column, row).
    pub fn cursor(&self) -> (u32, u32) {
        (self.column, self.row)
    }

    /// The surface, given back.
    pub fn into_surface(self) -> Surface<'a> {
        self.surface
    }

    /// Fills the whole surface with the background and puts the cursor at
    /// the top left.
    pub fn clear(&mut self) {
        self.surface.clear(self.background);
        self.column = 0;
        self.row = 0;
    }

    /// Writes one character, as [`crate::Console`]'s documentation says.
    pub fn write_char(&mut self, character: char) {
        match character {
            '\n' => {
                self.column = 0;
                self.next_line();
            }
            '\r' => self.column = 0,
            '\t' => {
                let stop = (self.column / 8).saturating_add(1).saturating_mul(8);
                self.column = stop.min(self.columns);
            }
            other => {
                if self.column >= self.columns {
                    self.column = 0;
                    self.next_line();
                }
                self.draw(other);
                self.column = self.column.saturating_add(1);
            }
        }
    }

    /// Draws `character`'s glyph in the cursor's cell, one square of
    /// `scale` by `scale` pixels for each of its pixels.
    fn draw(&mut self, character: char) {
        let glyph = font::glyph(character);
        let left = self
            .column
            .saturating_mul(CELL_WIDTH)
            .saturating_mul(self.scale);
        let top = self
            .row
            .saturating_mul(CELL_HEIGHT)
            .saturating_mul(self.scale);
        for row in 0..CELL_HEIGHT {
            let bits = glyph.row(row);
            for column in 0..CELL_WIDTH {
                let ink = bits & (0x80 >> column) != 0;
                let square = Rect {
                    x: left.saturating_add(column.saturating_mul(self.scale)),
                    y: top.saturating_add(row.saturating_mul(self.scale)),
                    width: self.scale,
                    height: self.scale,
                };
                let colour = if ink {
                    self.foreground
                } else {
                    self.background
                };
                self.surface.fill(square, colour);
            }
        }
    }

    /// Moves the cursor down a line; from the bottom line, moves the
    /// pixels of every cell up one cell row and fills the bottom row.
    fn next_line(&mut self) {
        if self.row.saturating_add(1) < self.rows {
            self.row = self.row.saturating_add(1);
            return;
        }
        let height = CELL_HEIGHT.saturating_mul(self.scale);
        let cells = Rect {
            x: 0,
            y: 0,
            width: self
                .columns
                .saturating_mul(CELL_WIDTH)
                .saturating_mul(self.scale),
            height: self.rows.saturating_mul(height),
        };
        self.surface.scroll_up(cells, height, self.background);
    }
}
