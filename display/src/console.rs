//! A text console on a surface.
//!
//! The surface is cut into a grid of character cells, each the font's
//! cell times the console's scale, from the top left corner; whatever is
//! left at the right and bottom edges, less than one cell, belongs to no
//! cell and is only ever cleared. A cursor names the cell the next
//! character goes in.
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
//! A scroll copies every cell row but the top one, one line of pixels at a
//! time, and clears one cell row: at 1920 by 1080 with the 8 by 16 cell
//! that is 1056 lines of 7680 bytes, 8 110 080 bytes read and written, and
//! 122 880 bytes cleared. A frame buffer is slow to read; keeping a copy in
//! ordinary memory and only writing to the frame buffer would halve the
//! traffic on it and is for a later change.

use core::fmt;

use crate::font::{self, CELL_HEIGHT, CELL_WIDTH};
use crate::{Colour, Error, Rect, Surface};

/// Columns between tab stops.
pub const TAB_WIDTH: u32 = 8;

/// A grid of character cells on a [`Surface`].
#[derive(Debug)]
pub struct Console<'a> {
    surface: Surface<'a>,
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
    /// A console filling `surface` with cells `scale` times the font's
    /// size, the cursor at the top left, drawing `foreground` on
    /// `background`. The surface is not cleared; call
    /// [`Console::clear`] for that. Refuses a scale of zero and a surface
    /// smaller than one cell.
    pub fn new(
        surface: Surface<'a>,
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
        Ok(Console {
            surface,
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

    /// The surface drawn on.
    pub fn surface(&self) -> &Surface<'a> {
        &self.surface
    }

    /// The surface, given back.
    pub fn into_surface(self) -> Surface<'a> {
        self.surface
    }

    /// The colours of characters drawn from now on, and of what clearing
    /// and scrolling leave.
    pub fn set_colours(&mut self, foreground: Colour, background: Colour) {
        self.foreground = foreground;
        self.background = background;
    }

    /// Fills the whole surface with the background, the edges that are in
    /// no cell included, and puts the cursor at the top left.
    pub fn clear(&mut self) {
        self.surface.clear(self.background);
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
                // Both products are inside the surface: the grid fits in
                // it.
                self.surface.draw_glyph(
                    self.column.saturating_mul(self.cell_width),
                    self.row.saturating_mul(self.cell_height),
                    font::glyph(other),
                    self.scale,
                    self.foreground,
                    self.background,
                );
                self.column = self.column.saturating_add(1);
            }
        }
    }

    /// Moves the cursor down a line, scrolling at the bottom.
    fn next_line(&mut self) {
        if self.row.saturating_add(1) < self.rows {
            self.row = self.row.saturating_add(1);
        } else {
            let grid = Rect {
                x: 0,
                y: 0,
                width: self.columns.saturating_mul(self.cell_width),
                height: self.rows.saturating_mul(self.cell_height),
            };
            self.surface
                .scroll_up(grid, self.cell_height, self.background);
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
