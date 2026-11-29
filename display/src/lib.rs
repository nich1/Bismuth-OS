//! Text on the firmware's basic display, drawn into a frame buffer whose
//! layout the firmware describes:
//!
//! - [`ModeInformation`]: the firmware's description of a display mode
//!   (the Graphics Output Protocol's mode information), read from its 36
//!   bytes and checked into a [`Layout`]: size, the step from one line to
//!   the next, and how a [`Colour`] becomes a pixel;
//! - [`Surface`]: pixels in bytes the caller lends, with a pixel set, a
//!   rectangle filled and a glyph drawn, all clipped to the visible area;
//!   with the `read-back` feature, and in the library's tests, also a
//!   pixel read and a rectangle scrolled, which read the bytes back (the
//!   kernel does not turn it on, so its surface can only be written);
//! - [`font`]: a fixed-width font for the printable ASCII characters,
//!   eight by sixteen pixels a cell, drawn for this project, with a
//!   replacement shape for every other character;
//! - [`Console`]: a grid of character cells on a surface, kept in bytes
//!   the caller lends and drawn from them, never read from the surface,
//!   with a cursor, control characters, wrapping and scrolling, written to
//!   through [`core::fmt::Write`];
//! - `ReadingConsole`, with the `read-back` feature and in the library's
//!   tests: the console as it was before it kept a grid, which scrolls by
//!   moving pixels, the reference the console's picture is held to.
//!
//! Nothing here touches the hardware: asking the firmware for a mode and
//! mapping the frame buffer are the caller's work, and the frame buffer
//! arrives as a byte slice with its length, never as an address. Nothing
//! allocates. Nothing is meant to panic: the lints below forbid indexing,
//! unchecked arithmetic and unwrapping, and every write goes through a
//! checked range of the slice, so no write can land outside it, in the
//! padding at the end of a line, or anywhere when a coordinate or size
//! overflows. The font sheet is turned into bits by `const` code when the
//! library is compiled, where a mistake is a compile error; that code is
//! the one place the indexing lints are allowed (`font.rs` says why).

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]
#![deny(
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unreachable,
    clippy::todo,
    clippy::unimplemented,
    clippy::panic_in_result_fn,
    clippy::unwrap_in_result,
    clippy::string_slice,
    clippy::fallible_impl_from
)]
// No lint covers `assert!` outside a function returning `Result`,
// `split_at`, `copy_from_slice`, `copy_within`, `chunks` or `windows`; the
// library uses `assert!` only in `const` items, where a failure stops the
// build, and none of the others.

#[cfg(test)]
mod tests;

mod console;
pub mod font;
mod glyphs;
mod mode;
#[cfg(any(test, feature = "read-back"))]
mod reading;
mod surface;

pub use console::{Console, covered};
pub use mode::{
    BYTES_PER_PIXEL, Channel, Colour, Layout, MODE_INFORMATION_SIZE, ModeInformation, PixelFormat,
    pixel_format,
};
#[cfg(any(test, feature = "read-back"))]
pub use reading::ReadingConsole;
pub use surface::{Rect, Surface};

/// Why a mode, a buffer or a console was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// Fewer than the 36 bytes of the mode information.
    Truncated,
    /// The mode is `PixelBltOnly`: it has no frame buffer to draw into.
    NoFrameBuffer,
    /// A pixel format past the ones UEFI 2.10 defines; the value is kept.
    UnknownPixelFormat(u32),
    /// A width or a height of zero.
    ZeroSize,
    /// Fewer pixels per scan line than the visible width.
    LineShorterThanWidth,
    /// A bit-mask mode with no bits for red, green or blue.
    EmptyMask,
    /// A bit-mask mode where two masks, the reserved one included, share a
    /// bit.
    OverlappingMasks,
    /// A bit-mask mode where the red, green or blue mask is not one run of
    /// bits. The specification does not promise a run; this library does
    /// not draw into such a mode.
    MaskNotContiguous,
    /// A bit-mask mode whose four masks, the reserved one included, do not
    /// between them cover all 32 bits, so the size of a pixel cannot be
    /// told from them. The specification states 32 bits a pixel only for
    /// the two 8-bit formats; with masks that use, say, only the low 16 or
    /// 24 bits a pixel may be 2 or 3 bytes, and drawing four bytes a pixel
    /// would land at the wrong places.
    PixelSizeUnclear,
    /// The frame buffer's size does not fit in 64 bits or in the machine's
    /// address width.
    Overflow,
    /// The frame buffer, or the bytes lent for it, are shorter than the
    /// mode needs: pixels per scan line times height times four.
    BufferTooSmall,
    /// A console scale of zero.
    ZeroScale,
    /// A surface too small for one character cell at the console's scale.
    SurfaceTooSmall,
    /// A console's grid with no room for one cell.
    NoCells,
}
