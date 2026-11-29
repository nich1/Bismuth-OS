//! Pixels in bytes the caller lends.
//!
//! A [`Surface`] holds a [`Layout`] and a byte slice at least
//! [`Layout::size`] long: ordinary memory in the tests, the mapped frame
//! buffer in the kernel. Every operation clips to the visible area, the
//! layout's width and height, and works in `u64` coordinates, so a
//! rectangle or a glyph may start anywhere and be any size, `u32::MAX`
//! included, without a sum wrapping round. Every byte written goes
//! through `get_mut` on a range inside one line's visible pixels, so no
//! write can reach past the slice, into a line's padding, or into the bytes
//! after [`Layout::size`].
//!
//! The methods that read pixels back, `Surface::pixel`,
//! `Surface::scroll_up` and `Surface::into_bytes`, exist only in the
//! library's own tests and with its `read-back` feature, which the boot
//! test's rendering on the development machine turns on and the kernel does
//! not: built for the kernel, a surface can only be written.

use crate::font::{CELL_HEIGHT, CELL_WIDTH, Glyph};
use crate::{BYTES_PER_PIXEL, Colour, Error, Layout};

/// A rectangle of pixels: `width` columns from `x` and `height` lines from
/// `y`. Any part of it outside the surface is ignored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    /// The leftmost column.
    pub x: u32,
    /// The top line.
    pub y: u32,
    /// Columns, from `x` rightwards.
    pub width: u32,
    /// Lines, from `y` downwards.
    pub height: u32,
}

/// The columns `x0..x1` and lines `y0..y1` of a rectangle that are on the
/// surface; empty when either range is.
#[derive(Debug, Clone, Copy)]
struct Clipped {
    x0: u32,
    x1: u32,
    y0: u32,
    y1: u32,
}

/// Pixels in borrowed bytes, laid out as a [`Layout`] says.
#[derive(Debug)]
pub struct Surface<'a> {
    bytes: &'a mut [u8],
    layout: Layout,
}

impl<'a> Surface<'a> {
    /// A surface over `bytes`, which must hold at least
    /// [`Layout::size`] bytes; bytes past that are never touched.
    pub fn new(bytes: &'a mut [u8], layout: Layout) -> Result<Surface<'a>, Error> {
        if bytes.len() < layout.size() {
            return Err(Error::BufferTooSmall);
        }
        Ok(Surface { bytes, layout })
    }

    /// The layout the surface draws with.
    pub fn layout(&self) -> &Layout {
        &self.layout
    }

    /// Visible pixels in a line.
    pub fn width(&self) -> u32 {
        self.layout.width()
    }

    /// Visible lines.
    pub fn height(&self) -> u32 {
        self.layout.height()
    }

    /// The bytes, given back.
    #[cfg(any(test, feature = "read-back"))]
    pub fn into_bytes(self) -> &'a mut [u8] {
        self.bytes
    }

    /// The raw 32-bit pixel at a visible position, or `None` off the
    /// surface.
    #[cfg(any(test, feature = "read-back"))]
    pub fn pixel(&self, x: u32, y: u32) -> Option<u32> {
        if x >= self.width() || y >= self.height() {
            return None;
        }
        let start = self.offset(x, y)?;
        let bytes = self.bytes.get(start..start.checked_add(4)?)?;
        bytes.try_into().ok().map(u32::from_le_bytes)
    }

    /// Sets one pixel; a position off the surface changes nothing.
    pub fn set_pixel(&mut self, x: u32, y: u32, colour: Colour) {
        let value = self.layout.encode(colour);
        self.span(
            u64::from(y),
            u64::from(x),
            u64::from(x).saturating_add(1),
            value,
        );
    }

    /// Fills the part of `area` that is on the surface.
    pub fn fill(&mut self, area: Rect, colour: Colour) {
        let value = self.layout.encode(colour);
        let clip = self.clip(area);
        for y in clip.y0..clip.y1 {
            self.span(u64::from(y), u64::from(clip.x0), u64::from(clip.x1), value);
        }
    }

    /// Fills the whole visible area.
    pub fn clear(&mut self, colour: Colour) {
        self.fill(
            Rect {
                x: 0,
                y: 0,
                width: self.width(),
                height: self.height(),
            },
            colour,
        );
    }

    /// Moves the part of `area` that is on the surface up by `lines`
    /// lines, within itself, and fills the lines left at its bottom with
    /// `colour`. Pixels above the area or beside it do not move and are
    /// not read; when `lines` is at least the clipped height, the whole
    /// area is filled.
    ///
    /// The cost is one read and one write of every moved pixel, line by
    /// line from the top, so a line is always read before anything is
    /// written over it, and one write of every filled pixel. The padding
    /// at the end of each line is neither read nor written. The console
    /// does not use it: it scrolls its own grid of cells and draws from
    /// that, so that nothing reads the frame buffer.
    #[cfg(any(test, feature = "read-back"))]
    pub fn scroll_up(&mut self, area: Rect, lines: u32, colour: Colour) {
        let clip = self.clip(area);
        let kept = clip.y1.saturating_sub(clip.y0).saturating_sub(lines);
        // `kept` is below the clipped height, so these sums stay below the
        // surface's height.
        let moved_end = clip.y0.saturating_add(kept);
        for y in clip.y0..moved_end {
            self.copy_line_part(y.saturating_add(lines), y, clip.x0, clip.x1);
        }
        let value = self.layout.encode(colour);
        for y in moved_end..clip.y1 {
            self.span(u64::from(y), u64::from(clip.x0), u64::from(clip.x1), value);
        }
    }

    /// Draws `glyph` with its cell's top left corner at (`x`, `y`), each
    /// of its pixels a `scale` by `scale` square: ink in `foreground`, the
    /// rest of the cell in `background`. The part off the surface is
    /// skipped; a scale of zero draws nothing.
    pub fn draw_glyph(
        &mut self,
        x: u32,
        y: u32,
        glyph: &Glyph,
        scale: u32,
        foreground: Colour,
        background: Colour,
    ) {
        let ink = self.layout.encode(foreground).to_le_bytes();
        let paper = self.layout.encode(background).to_le_bytes();
        let scale = u64::from(scale);
        let height = u64::from(self.height());
        let left = u64::from(x);
        // Every coordinate below is at most 2^32 + 16 * 2^32, so no sum or
        // product in `u64` can wrap.
        let right = left.saturating_add(u64::from(CELL_WIDTH).saturating_mul(scale));
        for row in 0..CELL_HEIGHT {
            let bits = glyph.row(row);
            let top = u64::from(y).saturating_add(u64::from(row).saturating_mul(scale));
            for line in top..top.saturating_add(scale).min(height) {
                // One slice for the glyph's whole line, clipped to the
                // width: its pixels are the glyph's columns from the left,
                // `scale` pixels each.
                let mut column = 0u32;
                let mut within = 0u64;
                for pixel in self.line_part(line, left, right).as_chunks_mut::<4>().0 {
                    *pixel = if bits & (0x80 >> column) != 0 {
                        ink
                    } else {
                        paper
                    };
                    within = within.saturating_add(1);
                    if within == scale {
                        within = 0;
                        column = column.saturating_add(1);
                    }
                }
            }
        }
    }

    /// The part of `area` on the surface.
    fn clip(&self, area: Rect) -> Clipped {
        let (width, height) = (self.width(), self.height());
        Clipped {
            x0: area.x.min(width),
            x1: area.x.saturating_add(area.width).min(width),
            y0: area.y.min(height),
            y1: area.y.saturating_add(area.height).min(height),
        }
    }

    /// The byte offset of a visible pixel.
    fn offset(&self, x: u32, y: u32) -> Option<usize> {
        let line = usize::try_from(y)
            .ok()?
            .checked_mul(self.layout.line_bytes())?;
        let column = usize::try_from(x).ok()?.checked_mul(4)?;
        line.checked_add(column)
    }

    /// The bytes of columns `x0..x1` of visible line `y`, clipped to the
    /// width; empty when nothing of it is visible.
    fn line_part(&mut self, y: u64, x0: u64, x1: u64) -> &mut [u8] {
        let width = u64::from(self.width());
        let (x0, x1) = (x0.min(width), x1.min(width));
        let range = (|| {
            if y >= u64::from(self.height()) || x0 >= x1 {
                return None;
            }
            let start = self.offset(u32::try_from(x0).ok()?, u32::try_from(y).ok()?)?;
            let length = usize::try_from(x1.checked_sub(x0)?)
                .ok()?
                .checked_mul(usize::try_from(BYTES_PER_PIXEL).ok()?)?;
            Some(start..start.checked_add(length)?)
        })();
        match range {
            Some(range) => self.bytes.get_mut(range).unwrap_or_default(),
            None => &mut [],
        }
    }

    /// Writes `value` to columns `x0..x1` of line `y`, clipped.
    fn span(&mut self, y: u64, x0: u64, x1: u64, value: u32) {
        let bytes = value.to_le_bytes();
        for pixel in self.line_part(y, x0, x1).as_chunks_mut::<4>().0 {
            *pixel = bytes;
        }
    }

    /// Copies columns `x0..x1` of visible line `from` to line `to`, which
    /// is above it.
    #[cfg(any(test, feature = "read-back"))]
    fn copy_line_part(&mut self, from: u32, to: u32, x0: u32, x1: u32) {
        let (Some(source), Some(target), Some(length)) = (
            self.offset(x0, from),
            self.offset(x0, to),
            x1.checked_sub(x0)
                .and_then(|pixels| usize::try_from(pixels).ok())
                .and_then(|pixels| pixels.checked_mul(4)),
        ) else {
            return;
        };
        // Lines are `line_bytes` apart and a line's visible part is no
        // longer than that, so the target part ends before the source line
        // starts and the two never overlap.
        let Some((head, tail)) = self.bytes.split_at_mut_checked(source) else {
            return;
        };
        let target = target
            .checked_add(length)
            .and_then(|end| head.get_mut(target..end));
        if let (Some(target), Some(source)) = (target, tail.get(..length)) {
            for (to, from) in target.iter_mut().zip(source) {
                *to = *from;
            }
        }
    }
}
