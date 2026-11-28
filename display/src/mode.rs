//! The firmware's description of a display mode, and the layout made from
//! it.
//!
//! The description is `EFI_GRAPHICS_OUTPUT_MODE_INFORMATION` (UEFI 2.10,
//! section 12.9, "Graphics Output Protocol", subsection 12.9.2): nine
//! little-endian 32-bit fields, 36 bytes, in this order: `Version`,
//! `HorizontalResolution`, `VerticalResolution`, `PixelFormat`, the four
//! masks of `PixelInformation` (`RedMask`, `GreenMask`, `BlueMask`,
//! `ReservedMask`) and `PixelsPerScanLine`.
//!
//! # The size of a pixel
//!
//! The specification states that a pixel is 32 bits in the two 8-bit
//! formats, `PixelRedGreenBlueReserved8BitPerColor` (0) and
//! `PixelBlueGreenRedReserved8BitPerColor` (1). For `PixelBitMask` (2) it
//! gives four 32-bit masks and does not state the size of a pixel; firmware
//! is known to work it out from the highest bit the masks use, so masks
//! that use only the low 16 or 24 bits may mean 2- or 3-byte pixels. This
//! library does not guess: it accepts a bit-mask mode only when the four
//! masks, the reserved one included, cover all 32 bits between them, so
//! that a pixel is four bytes whichever way it is read, and refuses the
//! rest ([`Error::PixelSizeUnclear`]).
//!
//! So every mode the library accepts has 32-bit pixels: a line starts
//! `4 * PixelsPerScanLine` bytes after the one above it, the pixels past
//! the visible width are padding that is not shown, and the frame buffer
//! holds `PixelsPerScanLine * VerticalResolution * 4` bytes.
//!
//! # Colours in a bit-mask mode
//!
//! A [`Colour`] gives 8 bits for each of red, green and blue. In a
//! bit-mask mode each channel's mask is a run of `n` bits, 1 to 32 wide,
//! and intensity grows with the masked value; an 8-bit value `v` becomes
//! `v * (2^n - 1) / 255` rounded to the nearest whole number (halves up),
//! so 0 is always 0, 255 always fills the mask, and every width in between
//! is scaled evenly. Bits of the reserved mask are written as zero. A mask that is not one run of bits is refused
//! ([`Error::MaskNotContiguous`]): the specification does not rule it out,
//! but gives no meaning to a gap in a channel's bits.

use crate::Error;

/// The size of `EFI_GRAPHICS_OUTPUT_MODE_INFORMATION` in bytes.
pub const MODE_INFORMATION_SIZE: usize = 36;

/// The size of one pixel in every mode the library accepts.
pub const BYTES_PER_PIXEL: u32 = 4;

/// The values of `EFI_GRAPHICS_PIXEL_FORMAT` (UEFI 2.10, 12.9.2).
pub mod pixel_format {
    /// `PixelRedGreenBlueReserved8BitPerColor`: byte 0 red, 1 green, 2
    /// blue, 3 reserved.
    pub const RED_GREEN_BLUE_RESERVED: u32 = 0;
    /// `PixelBlueGreenRedReserved8BitPerColor`: byte 0 blue, 1 green, 2
    /// red, 3 reserved.
    pub const BLUE_GREEN_RED_RESERVED: u32 = 1;
    /// `PixelBitMask`: the layout the four masks give.
    pub const BIT_MASK: u32 = 2;
    /// `PixelBltOnly`: no frame buffer, drawing only through the
    /// protocol's own calls.
    pub const BLT_ONLY: u32 = 3;
}

/// `EFI_GRAPHICS_OUTPUT_MODE_INFORMATION` as the firmware gives it,
/// unchecked. [`ModeInformation::layout`] checks it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModeInformation {
    /// `Version`; 0 in UEFI 2.10. Not checked.
    pub version: u32,
    /// `HorizontalResolution`: visible pixels in a line.
    pub horizontal_resolution: u32,
    /// `VerticalResolution`: visible lines.
    pub vertical_resolution: u32,
    /// `PixelFormat`, one of [`pixel_format`] or a value past them.
    pub pixel_format: u32,
    /// `PixelInformation.RedMask`; meaningful only in bit-mask format.
    pub red_mask: u32,
    /// `PixelInformation.GreenMask`.
    pub green_mask: u32,
    /// `PixelInformation.BlueMask`.
    pub blue_mask: u32,
    /// `PixelInformation.ReservedMask`.
    pub reserved_mask: u32,
    /// `PixelsPerScanLine`: pixels from the start of one line to the
    /// start of the next, padding included.
    pub pixels_per_scan_line: u32,
}

impl ModeInformation {
    /// Reads the structure from the first 36 bytes of `bytes`; any bytes
    /// after them are ignored.
    pub fn read(bytes: &[u8]) -> Result<ModeInformation, Error> {
        let field = |index: usize| -> Result<u32, Error> {
            let start = index.checked_mul(4).ok_or(Error::Truncated)?;
            let end = start.checked_add(4).ok_or(Error::Truncated)?;
            bytes
                .get(start..end)
                .and_then(|b| b.try_into().ok())
                .map(u32::from_le_bytes)
                .ok_or(Error::Truncated)
        };
        Ok(ModeInformation {
            version: field(0)?,
            horizontal_resolution: field(1)?,
            vertical_resolution: field(2)?,
            pixel_format: field(3)?,
            red_mask: field(4)?,
            green_mask: field(5)?,
            blue_mask: field(6)?,
            reserved_mask: field(7)?,
            pixels_per_scan_line: field(8)?,
        })
    }

    /// The structure's 36 bytes, the inverse of [`ModeInformation::read`].
    pub fn to_bytes(&self) -> [u8; MODE_INFORMATION_SIZE] {
        let mut out = [0; MODE_INFORMATION_SIZE];
        let fields = [
            self.version,
            self.horizontal_resolution,
            self.vertical_resolution,
            self.pixel_format,
            self.red_mask,
            self.green_mask,
            self.blue_mask,
            self.reserved_mask,
            self.pixels_per_scan_line,
        ];
        for (chunk, value) in out.as_chunks_mut::<4>().0.iter_mut().zip(fields) {
            *chunk = value.to_le_bytes();
        }
        out
    }

    /// Checks the mode against a frame buffer of `frame_buffer_size` bytes
    /// (the mode structure's `FrameBufferSize`) and returns its layout.
    ///
    /// Refuses, in this order: a format with no frame buffer or past the
    /// defined ones; in bit-mask format, an empty red, green or blue mask,
    /// masks that share a bit, a red, green or blue mask that is not one
    /// run of bits, and masks that do not between them cover all 32 bits;
    /// a width or height of zero; fewer pixels per scan
    /// line than the width; a size that does not fit in 64 bits or in a
    /// `usize`; and a frame buffer shorter than
    /// `PixelsPerScanLine * VerticalResolution * 4` bytes. A longer frame
    /// buffer is accepted; the bytes past that size are never written.
    pub fn layout(&self, frame_buffer_size: u64) -> Result<Layout, Error> {
        let format = match self.pixel_format {
            pixel_format::RED_GREEN_BLUE_RESERVED => PixelFormat::RedGreenBlue,
            pixel_format::BLUE_GREEN_RED_RESERVED => PixelFormat::BlueGreenRed,
            pixel_format::BIT_MASK => self.bit_mask()?,
            pixel_format::BLT_ONLY => return Err(Error::NoFrameBuffer),
            other => return Err(Error::UnknownPixelFormat(other)),
        };
        let width = self.horizontal_resolution;
        let height = self.vertical_resolution;
        if width == 0 || height == 0 {
            return Err(Error::ZeroSize);
        }
        if self.pixels_per_scan_line < width {
            return Err(Error::LineShorterThanWidth);
        }
        let line_bytes = u64::from(self.pixels_per_scan_line)
            .checked_mul(u64::from(BYTES_PER_PIXEL))
            .ok_or(Error::Overflow)?;
        let size = line_bytes
            .checked_mul(u64::from(height))
            .ok_or(Error::Overflow)?;
        let line_bytes = usize::try_from(line_bytes).map_err(|_| Error::Overflow)?;
        let size_bytes = usize::try_from(size).map_err(|_| Error::Overflow)?;
        if size > frame_buffer_size {
            return Err(Error::BufferTooSmall);
        }
        Ok(Layout {
            width,
            height,
            pixels_per_line: self.pixels_per_scan_line,
            line_bytes,
            size: size_bytes,
            format,
        })
    }

    fn bit_mask(&self) -> Result<PixelFormat, Error> {
        let (red, green, blue, reserved) = (
            self.red_mask,
            self.green_mask,
            self.blue_mask,
            self.reserved_mask,
        );
        if red == 0 || green == 0 || blue == 0 {
            return Err(Error::EmptyMask);
        }
        if red & green != 0
            || red & blue != 0
            || green & blue != 0
            || (red | green | blue) & reserved != 0
        {
            return Err(Error::OverlappingMasks);
        }
        let format = PixelFormat::BitMask {
            red: Channel::from_mask(red)?,
            green: Channel::from_mask(green)?,
            blue: Channel::from_mask(blue)?,
        };
        if red | green | blue | reserved != u32::MAX {
            return Err(Error::PixelSizeUnclear);
        }
        Ok(format)
    }
}

/// A colour with 8 bits each of red, green and blue; [`Layout::encode`]
/// turns it into the mode's pixel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Colour {
    /// Red, 0 to 255.
    pub red: u8,
    /// Green, 0 to 255.
    pub green: u8,
    /// Blue, 0 to 255.
    pub blue: u8,
}

impl Colour {
    /// A colour from its red, green and blue.
    pub const fn rgb(red: u8, green: u8, blue: u8) -> Colour {
        Colour { red, green, blue }
    }
}

/// How a mode's 32-bit pixel holds a colour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelFormat {
    /// Byte 0 red, 1 green, 2 blue, 3 reserved (written as zero).
    RedGreenBlue,
    /// Byte 0 blue, 1 green, 2 red, 3 reserved (written as zero).
    BlueGreenRed,
    /// Each channel a run of bits of the little-endian 32-bit pixel.
    BitMask {
        /// Where red goes.
        red: Channel,
        /// Where green goes.
        green: Channel,
        /// Where blue goes.
        blue: Channel,
    },
}

/// One channel of a bit-mask pixel: a run of `width` bits starting at bit
/// `shift`, so `shift + width` is at most 32.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Channel {
    shift: u32,
    width: u32,
}

impl Channel {
    /// The channel a nonzero mask describes, if its bits are one run.
    fn from_mask(mask: u32) -> Result<Channel, Error> {
        // A nonzero mask has fewer than 32 trailing zeros, so the shift is
        // in range.
        let shift = mask.trailing_zeros();
        let run = mask.checked_shr(shift).unwrap_or(0);
        // A run of ones plus one has no bit in common with it.
        if run & run.wrapping_add(1) != 0 {
            return Err(Error::MaskNotContiguous);
        }
        Ok(Channel {
            shift,
            width: run.count_ones(),
        })
    }

    /// The lowest bit of the channel.
    pub fn shift(self) -> u32 {
        self.shift
    }

    /// How many bits the channel has, 1 to 32.
    pub fn width(self) -> u32 {
        self.width
    }

    /// The channel's mask.
    pub fn mask(self) -> u32 {
        let ones = u64::MAX
            .checked_shr(64_u32.saturating_sub(self.width))
            .unwrap_or(0);
        u32::try_from(ones.checked_shl(self.shift).unwrap_or(0) & u64::from(u32::MAX)).unwrap_or(0)
    }

    /// An 8-bit intensity scaled to the channel's width and put in place:
    /// `value * (2^width - 1) / 255`, rounded to nearest with halves up.
    pub fn place(self, value: u8) -> u32 {
        let top = u64::MAX
            .checked_shr(64_u32.saturating_sub(self.width))
            .unwrap_or(0);
        // At most 255 * (2^32 - 1) + 127, far below 2^64: no wrap.
        let scaled = u64::from(value).wrapping_mul(top).wrapping_add(127) / 255;
        let placed = scaled.checked_shl(self.shift).unwrap_or(0);
        u32::try_from(placed & u64::from(u32::MAX)).unwrap_or(0)
    }
}

/// A checked mode: what a [`crate::Surface`] needs to draw into its frame
/// buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Layout {
    width: u32,
    height: u32,
    pixels_per_line: u32,
    line_bytes: usize,
    size: usize,
    format: PixelFormat,
}

impl Layout {
    /// Visible pixels in a line.
    pub fn width(&self) -> u32 {
        self.width
    }

    /// Visible lines.
    pub fn height(&self) -> u32 {
        self.height
    }

    /// Pixels from the start of one line to the start of the next.
    pub fn pixels_per_line(&self) -> u32 {
        self.pixels_per_line
    }

    /// Bytes from the start of one line to the start of the next.
    pub fn line_bytes(&self) -> usize {
        self.line_bytes
    }

    /// Bytes the frame buffer must hold: lines times bytes per line.
    pub fn size(&self) -> usize {
        self.size
    }

    /// How a pixel holds a colour.
    pub fn format(&self) -> PixelFormat {
        self.format
    }

    /// The 32-bit pixel for `colour`; it is stored little-endian.
    pub fn encode(&self, colour: Colour) -> u32 {
        let Colour { red, green, blue } = colour;
        match self.format {
            PixelFormat::RedGreenBlue => u32::from_le_bytes([red, green, blue, 0]),
            PixelFormat::BlueGreenRed => u32::from_le_bytes([blue, green, red, 0]),
            PixelFormat::BitMask {
                red: r,
                green: g,
                blue: b,
            } => r.place(red) | g.place(green) | b.place(blue),
        }
    }
}
