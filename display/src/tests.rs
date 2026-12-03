//! Tests for the library. Byte layouts are checked against values worked
//! out by hand from UEFI 2.10, section 12.9.2 (`EFI_GRAPHICS_OUTPUT_MODE_
//! INFORMATION` and `EFI_GRAPHICS_PIXEL_FORMAT`), written out here rather
//! than taken from the library. Drawing is checked against a model that
//! keeps one value per visible pixel and works pixel by pixel, over random
//! operations, with every byte outside the visible pixels checked too. The
//! console is checked by reading its cells back into text, and a stored
//! rendering of a sample text (`display/tests/data/sample.txt`) notices any
//! change to the font or to the drawing.

// Building test data indexes and adds freely; the crate's lints are for the
// library itself.
#![allow(
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic
)]

use super::*;
use core::fmt::Write as _;
use std::collections::HashMap;

// ---- Helpers ----

/// A tiny xorshift generator (Marsaglia, 2003) so the randomised tests are
/// the same on every run without a dependency.
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, limit: u64) -> u64 {
        self.next() % limit
    }

    fn byte(&mut self) -> u8 {
        self.next() as u8
    }

    fn colour(&mut self) -> Colour {
        Colour::rgb(self.byte(), self.byte(), self.byte())
    }

    /// A position along a side of `size` pixels: often at or near either
    /// edge, sometimes far past it, up to `u32::MAX`.
    fn position(&mut self, size: u32) -> u32 {
        match self.below(6) {
            0 => 0,
            1 => size.saturating_sub(self.below(3) as u32),
            2 => size + self.below(3) as u32,
            3 => u32::MAX - self.below(3) as u32,
            4 => self.next() as u32,
            _ => self.below(u64::from(size) + 1) as u32,
        }
    }

    /// A length along a side of `size` pixels: zero, small, the side, or
    /// near `u32::MAX`.
    fn extent(&mut self, size: u32) -> u32 {
        match self.below(6) {
            0 => 0,
            1 => 1,
            2 => size + 1 - self.below(3) as u32,
            3 => u32::MAX - self.below(3) as u32,
            4 => self.next() as u32,
            _ => self.below(u64::from(size) + 2) as u32,
        }
    }
}

/// A mode description with the given fields and version 0.
fn info(width: u32, height: u32, per_line: u32, format: u32, masks: [u32; 4]) -> ModeInformation {
    ModeInformation {
        version: 0,
        horizontal_resolution: width,
        vertical_resolution: height,
        pixel_format: format,
        red_mask: masks[0],
        green_mask: masks[1],
        blue_mask: masks[2],
        reserved_mask: masks[3],
        pixels_per_scan_line: per_line,
    }
}

/// The layout of a mode that must be accepted, with a frame buffer of
/// exactly the size it needs.
fn layout(width: u32, height: u32, per_line: u32, format: u32, masks: [u32; 4]) -> Layout {
    let size = u64::from(per_line) * u64::from(height) * 4;
    info(width, height, per_line, format, masks)
        .layout(size)
        .expect("mode is accepted")
}

const RGB: u32 = pixel_format::RED_GREEN_BLUE_RESERVED;
const BGR: u32 = pixel_format::BLUE_GREEN_RED_RESERVED;
const MASK: u32 = pixel_format::BIT_MASK;
const NO_MASKS: [u32; 4] = [0; 4];
/// Red in bits 16 to 23, green 8 to 15, blue 0 to 7, the top byte reserved.
const MASKS_XRGB: [u32; 4] = [0x00FF_0000, 0x0000_FF00, 0x0000_00FF, 0xFF00_0000];
/// Red in bits 0 to 7, green 8 to 15, blue 16 to 23.
const MASKS_XBGR: [u32; 4] = [0x0000_00FF, 0x0000_FF00, 0x00FF_0000, 0xFF00_0000];
/// Five bits of red at the top of the low half, six of green, five of blue,
/// the high half reserved. (The library accepts a bit-mask mode only when
/// the four masks cover all 32 bits.)
const MASKS_565: [u32; 4] = [0xF800, 0x07E0, 0x001F, 0xFFFF_0000];
/// Ten bits each, red highest, the top two bits reserved.
const MASKS_101010: [u32; 4] = [0x3FF0_0000, 0x000F_FC00, 0x0000_03FF, 0xC000_0000];
/// Narrow, uneven channels: three bits of red, three of green, five of
/// blue, and the 21 bits above them reserved.
const MASKS_ODD: [u32; 4] = [0x0000_0007, 0x0000_0038, 0x0000_07C0, 0xFFFF_F800];

/// Every format the random tests draw in.
const FORMATS: [(u32, [u32; 4]); 7] = [
    (RGB, NO_MASKS),
    (BGR, NO_MASKS),
    (MASK, MASKS_XRGB),
    (MASK, MASKS_XBGR),
    (MASK, MASKS_565),
    (MASK, MASKS_101010),
    (MASK, MASKS_ODD),
];

/// The four bytes at `offset`, as a pixel.
fn pixel_at(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

// ---- Mode information ----

/// A 1024 by 768 mode, blue-green-red, 1088 pixels a line (UEFI 2.10,
/// 12.9.2: nine little-endian u32 fields), written out byte by byte.
const MODE_BYTES: [u8; 36] = [
    0x00, 0x00, 0x00, 0x00, // Version 0
    0x00, 0x04, 0x00, 0x00, // HorizontalResolution 1024
    0x00, 0x03, 0x00, 0x00, // VerticalResolution 768
    0x01, 0x00, 0x00, 0x00, // PixelFormat 1, PixelBlueGreenRedReserved8BitPerColor
    0x00, 0x00, 0xFF, 0x00, // RedMask 0x00FF0000
    0x00, 0xFF, 0x00, 0x00, // GreenMask 0x0000FF00
    0xFF, 0x00, 0x00, 0x00, // BlueMask 0x000000FF
    0x00, 0x00, 0x00, 0xFF, // ReservedMask 0xFF000000
    0x40, 0x04, 0x00, 0x00, // PixelsPerScanLine 1088
];

#[test]
fn mode_information_is_read_from_its_bytes() {
    let mode = ModeInformation::read(&MODE_BYTES).unwrap();
    assert_eq!(mode, info(1024, 768, 1088, BGR, MASKS_XRGB));
    assert_eq!(mode.to_bytes(), MODE_BYTES);

    // Bytes after the structure are ignored.
    let mut longer = MODE_BYTES.to_vec();
    longer.extend([0xAA; 12]);
    assert_eq!(ModeInformation::read(&longer), Ok(mode));

    // Each field lands where the specification puts it.
    for field in 0..9 {
        let mut bytes = [0u8; 36];
        bytes[field * 4..field * 4 + 4].copy_from_slice(&0x1234_5678u32.to_le_bytes());
        let read = ModeInformation::read(&bytes).unwrap();
        let fields = [
            read.version,
            read.horizontal_resolution,
            read.vertical_resolution,
            read.pixel_format,
            read.red_mask,
            read.green_mask,
            read.blue_mask,
            read.reserved_mask,
            read.pixels_per_scan_line,
        ];
        for (index, value) in fields.into_iter().enumerate() {
            assert_eq!(value, if index == field { 0x1234_5678 } else { 0 });
        }
        assert_eq!(read.to_bytes(), bytes);
    }
}

#[test]
fn short_mode_information_is_refused() {
    for length in 0..36 {
        assert_eq!(
            ModeInformation::read(&MODE_BYTES[..length]),
            Err(Error::Truncated),
            "{length} bytes"
        );
    }
}

#[test]
fn layout_follows_the_mode() {
    let mode = ModeInformation::read(&MODE_BYTES).unwrap();
    // 1088 pixels of 4 bytes a line, 768 lines.
    let layout = mode.layout(3_342_336).unwrap();
    assert_eq!(layout.width(), 1024);
    assert_eq!(layout.height(), 768);
    assert_eq!(layout.pixels_per_line(), 1088);
    assert_eq!(layout.line_bytes(), 4352);
    assert_eq!(layout.size(), 3_342_336);
    assert_eq!(layout.format(), PixelFormat::BlueGreenRed);
    // A bigger frame buffer is fine; one byte short is not.
    assert_eq!(mode.layout(u64::MAX), Ok(layout));
    assert_eq!(mode.layout(3_342_335), Err(Error::BufferTooSmall));
    assert_eq!(mode.layout(0), Err(Error::BufferTooSmall));

    // No padding: the line is exactly the width.
    let tight = layout_of(info(3, 2, 3, RGB, NO_MASKS), 24);
    assert_eq!((tight.line_bytes(), tight.size()), (12, 24));
    // The version is not checked.
    let mut versioned = info(3, 2, 3, RGB, NO_MASKS);
    versioned.version = 7;
    assert_eq!(versioned.layout(24), Ok(tight));
}

fn layout_of(mode: ModeInformation, size: u64) -> Layout {
    mode.layout(size).unwrap()
}

#[test]
fn masks_are_ignored_outside_bit_mask_format() {
    // UEFI 2.10, 12.9.2: the masks are only valid in PixelBitMask format.
    for format in [RGB, BGR] {
        for masks in [[0; 4], [u32::MAX; 4], [1, 1, 2, 4]] {
            assert!(info(4, 4, 4, format, masks).layout(64).is_ok());
        }
    }
}

#[test]
fn every_refusal_has_its_reason() {
    let good = info(4, 3, 5, MASK, MASKS_565);
    assert!(good.layout(60).is_ok());
    let with = |change: &dyn Fn(&mut ModeInformation)| {
        let mut mode = good;
        change(&mut mode);
        mode.layout(u64::MAX)
    };

    assert_eq!(
        with(&|m| m.pixel_format = pixel_format::BLT_ONLY),
        Err(Error::NoFrameBuffer)
    );
    // 4 is PixelFormatMax, which is a bound and not a format.
    for format in [4, 5, 0x8000_0000, u32::MAX] {
        assert_eq!(
            with(&|m| m.pixel_format = format),
            Err(Error::UnknownPixelFormat(format))
        );
    }
    assert_eq!(with(&|m| m.horizontal_resolution = 0), Err(Error::ZeroSize));
    assert_eq!(with(&|m| m.vertical_resolution = 0), Err(Error::ZeroSize));
    assert_eq!(
        with(&|m| m.pixels_per_scan_line = 3),
        Err(Error::LineShorterThanWidth)
    );
    assert_eq!(
        with(&|m| m.pixels_per_scan_line = 0),
        Err(Error::LineShorterThanWidth)
    );
    assert_eq!(with(&|m| m.red_mask = 0), Err(Error::EmptyMask));
    assert_eq!(with(&|m| m.green_mask = 0), Err(Error::EmptyMask));
    assert_eq!(with(&|m| m.blue_mask = 0), Err(Error::EmptyMask));
    // Each pair of masks sharing one bit.
    assert_eq!(with(&|m| m.red_mask = 0xF820), Err(Error::OverlappingMasks));
    assert_eq!(with(&|m| m.red_mask = 0xF801), Err(Error::OverlappingMasks));
    assert_eq!(
        with(&|m| m.green_mask = 0x07E1),
        Err(Error::OverlappingMasks)
    );
    assert_eq!(
        with(&|m| m.reserved_mask = 0x0001_0800),
        Err(Error::OverlappingMasks)
    );
    assert_eq!(
        with(&|m| m.reserved_mask = 0x0001_0020),
        Err(Error::OverlappingMasks)
    );
    assert_eq!(
        with(&|m| m.reserved_mask = 0x0001_0001),
        Err(Error::OverlappingMasks)
    );
    // A reserved mask with gaps is fine: it is never written. Here red
    // fills the gap, eight bits at 16.
    assert!(
        with(&|m| {
            m.red_mask = 0x00FF_0000;
            m.reserved_mask = 0xFF00_F800;
        })
        .is_ok()
    );
    // A gap in a red, green or blue mask.
    assert_eq!(
        with(&|m| m.red_mask = 0xD800),
        Err(Error::MaskNotContiguous)
    );
    assert_eq!(
        with(&|m| m.green_mask = 0x0420),
        Err(Error::MaskNotContiguous)
    );
    assert_eq!(
        with(&|m| m.blue_mask = 0x0015),
        Err(Error::MaskNotContiguous)
    );
    assert_eq!(
        with(&|m| {
            m.blue_mask = 0x8000_0001;
            m.reserved_mask = 0x7FFF_0000;
        }),
        Err(Error::MaskNotContiguous)
    );
    // Masks that leave a bit uncovered: the red mask one bit narrower.
    assert_eq!(with(&|m| m.red_mask = 0xF000), Err(Error::PixelSizeUnclear));
    // The order: a gap in a mask is reported before the bits it leaves
    // uncovered (0xD800 above leaves bit 13 in no mask), and uncovered bits
    // before a zero size.
    assert_eq!(
        with(&|m| {
            m.reserved_mask = 0;
            m.horizontal_resolution = 0;
        }),
        Err(Error::PixelSizeUnclear)
    );
    // 4 * (2^32 - 1) * (2^32 - 1) bytes does not fit in 64 bits.
    assert_eq!(
        with(&|m| {
            m.pixels_per_scan_line = u32::MAX;
            m.vertical_resolution = u32::MAX;
        }),
        Err(Error::Overflow)
    );
    // Just below: 4 * (2^32 - 1) * 2^30 fits, and needs that many bytes.
    let big = with(&|m| {
        m.pixels_per_scan_line = u32::MAX;
        m.vertical_resolution = 1 << 30;
    })
    .unwrap();
    assert_eq!(big.size() as u64, 4 * u64::from(u32::MAX) * (1 << 30));
    assert_eq!(big.line_bytes() as u64, 4 * u64::from(u32::MAX));
    assert_eq!(good.layout(59), Err(Error::BufferTooSmall));
}

#[test]
fn bit_mask_modes_need_masks_that_cover_32_bits() {
    // UEFI 2.10, 12.9.2 gives a bit-mask pixel four 32-bit masks but not a
    // size, so a mode is accepted only when the masks leave no bit out.
    let mode = |masks: [u32; 4]| info(2, 2, 2, MASK, masks).layout(u64::MAX);
    // 16 bits: 5-6-5 with no reserved mask, as a 2-byte pixel would have.
    assert_eq!(
        mode([0xF800, 0x07E0, 0x001F, 0]),
        Err(Error::PixelSizeUnclear)
    );
    // 24 bits: 8-8-8 with no reserved mask, as a 3-byte pixel would have.
    assert_eq!(
        mode([0xFF_0000, 0xFF00, 0xFF, 0]),
        Err(Error::PixelSizeUnclear)
    );
    // 31 bits: 10-10-10 with one reserved bit, at the top or not.
    assert_eq!(
        mode([0x3FF0_0000, 0x000F_FC00, 0x3FF, 0x4000_0000]),
        Err(Error::PixelSizeUnclear)
    );
    assert_eq!(
        mode([0x3FF0_0000, 0x000F_FC00, 0x3FF, 0x8000_0000]),
        Err(Error::PixelSizeUnclear)
    );
    // 32 bits with a reserved mask, and with none.
    assert!(mode(MASKS_101010).is_ok());
    assert!(mode(MASKS_565).is_ok());
    assert!(mode([0xFFC0_0000, 0x003F_F800, 0x7FF, 0]).is_ok());
    assert!(mode([0xFFFF_FFFC, 0x2, 0x1, 0]).is_ok());
    // An accepted mode is four bytes a pixel.
    assert_eq!(mode(MASKS_565).unwrap().line_bytes(), 8);
}

#[test]
fn bit_mask_channels_are_read_from_their_masks() {
    let PixelFormat::BitMask { red, green, blue } = layout(1, 1, 1, MASK, MASKS_101010).format()
    else {
        panic!("not a bit-mask format");
    };
    assert_eq!(
        (red.shift(), red.width(), red.mask()),
        (20, 10, 0x3FF0_0000)
    );
    assert_eq!(
        (green.shift(), green.width(), green.mask()),
        (10, 10, 0x000F_FC00)
    );
    assert_eq!(
        (blue.shift(), blue.width(), blue.mask()),
        (0, 10, 0x0000_03FF)
    );

    // The widest channels three masks can have: 30, 1 and 1 bits.
    let PixelFormat::BitMask { red, green, blue } =
        layout(1, 1, 1, MASK, [0xFFFF_FFFC, 0x2, 0x1, 0]).format()
    else {
        panic!("not a bit-mask format");
    };
    assert_eq!((red.shift(), red.width(), red.mask()), (2, 30, 0xFFFF_FFFC));
    assert_eq!((green.shift(), green.width()), (1, 1));
    assert_eq!((blue.shift(), blue.width()), (0, 1));
    assert_eq!(red.place(255), 0xFFFF_FFFC);
    // 128 * (2^30 - 1) / 255 = 538 976 287.62..., rounded up.
    assert_eq!(red.place(128), 538_976_288 << 2);
}

/// One pixel of each format, written into a 3 by 2 surface with 4 pixels a
/// line at (1, 1), so at byte 4 * (4 + 1) = 20; every other byte keeps its
/// sentinel.
fn one_pixel(format: u32, masks: [u32; 4], colour: Colour) -> [u8; 4] {
    let layout = layout(3, 2, 4, format, masks);
    let mut bytes = vec![0xA5u8; 32 + 3];
    let mut surface = Surface::new(&mut bytes, layout).unwrap();
    surface.set_pixel(1, 1, colour);
    for (index, &byte) in bytes.iter().enumerate() {
        if !(20..24).contains(&index) {
            assert_eq!(byte, 0xA5, "byte {index} changed");
        }
    }
    bytes[20..24].try_into().unwrap()
}

#[test]
fn each_pixel_format_writes_the_bytes_the_specification_gives() {
    let colour = Colour::rgb(0x12, 0x34, 0x56);
    // UEFI 2.10, 12.9.2, PixelRedGreenBlueReserved8BitPerColor: byte 0 red,
    // byte 1 green, byte 2 blue, byte 3 reserved.
    assert_eq!(one_pixel(RGB, NO_MASKS, colour), [0x12, 0x34, 0x56, 0x00]);
    // PixelBlueGreenRedReserved8BitPerColor: byte 0 blue, 1 green, 2 red.
    assert_eq!(one_pixel(BGR, NO_MASKS, colour), [0x56, 0x34, 0x12, 0x00]);
    // PixelBitMask with red 0x00FF0000, green 0x0000FF00, blue 0x000000FF:
    // the value 0x00123456, little-endian.
    assert_eq!(
        one_pixel(MASK, MASKS_XRGB, colour),
        [0x56, 0x34, 0x12, 0x00]
    );
    // Red 0x000000FF, green 0x0000FF00, blue 0x00FF0000: 0x00563412.
    assert_eq!(
        one_pixel(MASK, MASKS_XBGR, colour),
        [0x12, 0x34, 0x56, 0x00]
    );
    // White fills every mask bit and leaves the reserved byte at zero.
    let white = Colour::rgb(255, 255, 255);
    assert_eq!(one_pixel(RGB, NO_MASKS, white), [0xFF, 0xFF, 0xFF, 0x00]);
    assert_eq!(one_pixel(MASK, MASKS_XRGB, white), [0xFF, 0xFF, 0xFF, 0x00]);
}

#[test]
fn bit_mask_channels_scale_eight_bits_to_their_width() {
    // 5-6-5: 255 fills a channel, 0 empties it, and 128 becomes
    // round(128 * 31 / 255) = round(15.56) = 16 in five bits and
    // round(128 * 63 / 255) = round(31.62) = 32 in six.
    // Red 255, green 128, blue 0: 31 << 11 | 32 << 5 = 0xFC00.
    assert_eq!(
        one_pixel(MASK, MASKS_565, Colour::rgb(255, 128, 0)),
        [0x00, 0xFC, 0, 0]
    );
    // Red 0, green 255, blue 128: 63 << 5 | 16 = 0x07F0.
    assert_eq!(
        one_pixel(MASK, MASKS_565, Colour::rgb(0, 255, 128)),
        [0xF0, 0x07, 0, 0]
    );
    // Red 128, green 0, blue 255: 16 << 11 | 31 = 0x801F.
    assert_eq!(
        one_pixel(MASK, MASKS_565, Colour::rgb(128, 0, 255)),
        [0x1F, 0x80, 0, 0]
    );

    // 10-10-10 with two reserved bits: 128 becomes
    // round(128 * 1023 / 255) = round(513.51) = 514 = 0x202.
    // Red 255, green 128, blue 0: 0x3FF << 20 | 0x202 << 10 = 0x3FF80800.
    assert_eq!(
        one_pixel(MASK, MASKS_101010, Colour::rgb(255, 128, 0)),
        [0x00, 0x08, 0xF8, 0x3F]
    );
    // Red 0, green 255, blue 128: 0x3FF << 10 | 0x202 = 0x000FFE02.
    assert_eq!(
        one_pixel(MASK, MASKS_101010, Colour::rgb(0, 255, 128)),
        [0x02, 0xFE, 0x0F, 0x00]
    );

    // Three bits: 128 becomes round(128 * 7 / 255) = round(3.51) = 4, and
    // one bit: 127 is round(0.498) = 0 and 128 round(0.502) = 1.
    let PixelFormat::BitMask { red, .. } = layout(1, 1, 1, MASK, MASKS_ODD).format() else {
        panic!("not a bit-mask format");
    };
    assert_eq!([red.place(0), red.place(128), red.place(255)], [0, 4, 7]);
    let PixelFormat::BitMask { green, .. } =
        layout(1, 1, 1, MASK, [0xFFFF_FFFC, 0x2, 0x1, 0]).format()
    else {
        panic!("not a bit-mask format");
    };
    assert_eq!(
        [
            green.place(0),
            green.place(127),
            green.place(128),
            green.place(255)
        ],
        [0, 0, 2, 2]
    );

    // Every value, every width: the exact rounded scale, monotonic.
    for width in 1..=30u32 {
        let mask = u32::MAX >> (32 - width);
        let reserved = !(mask << 2 | 0x3);
        let PixelFormat::BitMask { red, .. } =
            layout(1, 1, 1, MASK, [mask << 2, 0x2, 0x1, reserved]).format()
        else {
            panic!("not a bit-mask format");
        };
        let top = u64::from(mask);
        let mut previous = 0;
        for value in 0..=255u8 {
            let placed = red.place(value);
            let exact = (u64::from(value) * top * 2 + 255) / 510;
            assert_eq!(u64::from(placed >> 2), exact, "width {width} value {value}");
            assert!(placed >= previous);
            previous = placed;
        }
        assert_eq!(red.place(255), mask << 2);
    }
}

// ---- Surface ----

#[test]
fn a_surface_needs_the_whole_frame_buffer() {
    let layout = layout(3, 2, 4, RGB, NO_MASKS);
    let mut short = [0u8; 31];
    assert_eq!(
        Surface::new(&mut short, layout).err(),
        Some(Error::BufferTooSmall)
    );
    let mut exact = [0u8; 32];
    let surface = Surface::new(&mut exact, layout).unwrap();
    assert_eq!((surface.width(), surface.height()), (3, 2));
    assert_eq!(surface.layout(), &layout);
    assert_eq!(surface.pixel(2, 1), Some(0));
    assert_eq!(surface.pixel(3, 1), None);
    assert_eq!(surface.pixel(2, 2), None);
    assert_eq!(surface.into_bytes().len(), 32);
}

#[test]
fn fills_are_clipped_at_every_edge() {
    let layout = layout(5, 4, 7, RGB, NO_MASKS);
    let mut bytes = vec![0xEEu8; layout.size() + 5];
    let mut surface = Surface::new(&mut bytes, layout).unwrap();
    let red = Colour::rgb(0xFF, 0, 0);
    // Wholly off the surface, or empty.
    for area in [
        Rect {
            x: 5,
            y: 0,
            width: 9,
            height: 9,
        },
        Rect {
            x: 0,
            y: 4,
            width: 9,
            height: 9,
        },
        Rect {
            x: u32::MAX,
            y: u32::MAX,
            width: u32::MAX,
            height: u32::MAX,
        },
        Rect {
            x: 1,
            y: 1,
            width: 0,
            height: 3,
        },
        Rect {
            x: 1,
            y: 1,
            width: 3,
            height: 0,
        },
    ] {
        surface.fill(area, red);
    }
    surface.set_pixel(5, 0, red);
    surface.set_pixel(0, 4, red);
    surface.set_pixel(u32::MAX, u32::MAX, red);
    assert!(bytes.iter().all(|&b| b == 0xEE));

    // From (3, 2) to past both edges: columns 3 and 4 of lines 2 and 3.
    let mut surface = Surface::new(&mut bytes, layout).unwrap();
    surface.fill(
        Rect {
            x: 3,
            y: 2,
            width: u32::MAX,
            height: u32::MAX,
        },
        red,
    );
    for (index, &byte) in bytes.iter().enumerate() {
        let (line, column) = (index / 28, index % 28 / 4);
        let inside = line < 4 && (2..4).contains(&line) && (3..5).contains(&column);
        let expected = if inside {
            [0xFF, 0, 0, 0][index % 4]
        } else {
            0xEE
        };
        assert_eq!(byte, expected, "byte {index}");
    }
}

/// Without the clipping of the lines a fill or a glyph visits to the
/// surface's height, these run for about 2^32 lines and still draw the
/// right pixels; the time limit makes that a failure instead of a hang.
#[test]
fn huge_fills_and_glyphs_visit_only_the_visible_lines() {
    let (done, finished) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let layout = layout(4, 4, 4, RGB, NO_MASKS);
        let mut bytes = vec![0u8; layout.size()];
        let mut surface = Surface::new(&mut bytes, layout).unwrap();
        let (ink, paper) = (Colour::rgb(1, 2, 3), Colour::rgb(4, 5, 6));
        let all = Rect {
            x: 0,
            y: 0,
            width: u32::MAX,
            height: u32::MAX,
        };
        surface.fill(all, ink);
        surface.draw_glyph(0, 0, font::glyph('A'), u32::MAX, ink, paper);
        done.send(surface.pixel(3, 3)).unwrap();
    });
    let pixel = finished.recv_timeout(std::time::Duration::from_secs(10));
    // Row 0 of every glyph is empty, so a scale this large paints paper.
    assert_eq!(pixel, Ok(Some(0x0006_0504)));
}

#[test]
fn a_glyph_is_drawn_bit_for_bit_and_scaled() {
    let layout = layout(20, 40, 21, BGR, NO_MASKS);
    let mut bytes = vec![0u8; layout.size()];
    let mut surface = Surface::new(&mut bytes, layout).unwrap();
    let (ink, paper) = (Colour::rgb(1, 2, 3), Colour::rgb(4, 5, 6));
    surface.draw_glyph(2, 3, font::glyph('R'), 2, ink, paper);
    let (ink, paper) = (layout.encode(ink), layout.encode(paper));
    let glyph = font::glyph('R');
    for y in 0..40 {
        for x in 0..20 {
            let expected = if (2..18).contains(&x) && (3..35).contains(&y) {
                let bit = glyph.rows()[(y - 3) as usize / 2] & (0x80 >> ((x - 2) / 2));
                if bit != 0 { ink } else { paper }
            } else {
                0
            };
            assert_eq!(surface.pixel(x, y), Some(expected), "({x}, {y})");
        }
    }
    // The leftmost column of a row is its top bit: 'R' starts with its
    // stem in column 1 on row 2.
    assert_eq!(glyph.rows()[2] >> 6, 0b01);
    assert!(glyph.ink(1, 2) && !glyph.ink(0, 2) && !glyph.ink(8, 2) && !glyph.ink(1, 16));
}

#[test]
fn scrolling_moves_lines_up_within_the_area() {
    // Six lines of four pixels, each pixel its own value, scrolled in the
    // area of columns 1 to 2 and lines 1 to 4.
    let layout = layout(4, 6, 5, MASK, MASKS_XRGB);
    let mut bytes = vec![0x77u8; layout.size()];
    let mut surface = Surface::new(&mut bytes, layout).unwrap();
    for y in 0..6 {
        for x in 0..4 {
            surface.set_pixel(x, y, Colour::rgb(0, y as u8, x as u8));
        }
    }
    let fill = Colour::rgb(9, 9, 9);
    surface.scroll_up(
        Rect {
            x: 1,
            y: 1,
            width: 2,
            height: 4,
        },
        1,
        fill,
    );
    let at = |s: &Surface, x, y| s.pixel(x, y).unwrap();
    for y in 0..6 {
        for x in 0..4 {
            let expected = if !(1..3).contains(&x) || !(1..5).contains(&y) {
                y << 8 | x
            } else if y < 4 {
                (y + 1) << 8 | x
            } else {
                0x09_0909
            };
            assert_eq!(at(&surface, x, y), expected, "({x}, {y})");
        }
    }
    // Scrolling by the area's height or more fills it.
    surface.scroll_up(
        Rect {
            x: 0,
            y: 4,
            width: 9,
            height: 9,
        },
        2,
        fill,
    );
    surface.scroll_up(
        Rect {
            x: 0,
            y: 0,
            width: 4,
            height: 1,
        },
        u32::MAX,
        fill,
    );
    for x in 0..4 {
        for y in [0, 4, 5] {
            assert_eq!(at(&surface, x, y), 0x09_0909, "({x}, {y})");
        }
    }
    // By zero changes nothing.
    let before: Vec<u32> = (0..24).map(|i| at(&surface, i % 4, i / 4)).collect();
    surface.scroll_up(
        Rect {
            x: 0,
            y: 0,
            width: 4,
            height: 6,
        },
        0,
        fill,
    );
    let after: Vec<u32> = (0..24).map(|i| at(&surface, i % 4, i / 4)).collect();
    assert_eq!(before, after);
    // The padding pixel of every line was never touched.
    for line in 0..6 {
        assert_eq!(&bytes[line * 20 + 16..line * 20 + 20], &[0x77; 4]);
    }
}

/// One drawing operation for the model test.
#[derive(Debug, Clone, Copy)]
enum Operation {
    Pixel(u32, u32, Colour),
    Fill(Rect, Colour),
    Scroll(Rect, u32, Colour),
    Glyph(u32, u32, char, u32, Colour, Colour),
    Clear(Colour),
}

/// The surface as a model sees it: one value per visible pixel, each
/// operation done pixel by pixel from its definition.
struct Model {
    width: u32,
    height: u32,
    pixels: Vec<u32>,
}

impl Model {
    fn get(&self, x: u32, y: u32) -> u32 {
        self.pixels[(y * self.width + x) as usize]
    }

    fn apply(&mut self, layout: &Layout, operation: Operation) {
        let inside = |area: Rect, x: u32, y: u32| {
            u64::from(x) >= u64::from(area.x)
                && u64::from(x) < u64::from(area.x) + u64::from(area.width)
                && u64::from(y) >= u64::from(area.y)
                && u64::from(y) < u64::from(area.y) + u64::from(area.height)
        };
        let old = self.pixels.clone();
        for y in 0..self.height {
            for x in 0..self.width {
                let index = (y * self.width + x) as usize;
                let new = match operation {
                    Operation::Pixel(px, py, colour) => {
                        (px == x && py == y).then(|| layout.encode(colour))
                    }
                    Operation::Fill(area, colour) => {
                        inside(area, x, y).then(|| layout.encode(colour))
                    }
                    Operation::Clear(colour) => Some(layout.encode(colour)),
                    Operation::Scroll(area, lines, colour) => inside(area, x, y).then(|| {
                        // The area's last visible line, plus one.
                        let bottom = (u64::from(area.y) + u64::from(area.height))
                            .min(u64::from(self.height));
                        let source = u64::from(y) + u64::from(lines);
                        if source < bottom {
                            old[(source as u32 * self.width + x) as usize]
                        } else {
                            layout.encode(colour)
                        }
                    }),
                    Operation::Glyph(gx, gy, character, scale, ink, paper) => {
                        let (dx, dy) = (
                            i128::from(x) - i128::from(gx),
                            i128::from(y) - i128::from(gy),
                        );
                        let scale = i128::from(scale);
                        (scale > 0 && dx >= 0 && dy >= 0 && dx < 8 * scale && dy < 16 * scale).then(
                            || {
                                let glyph = font::glyph(character);
                                if glyph.ink((dx / scale) as u32, (dy / scale) as u32) {
                                    layout.encode(ink)
                                } else {
                                    layout.encode(paper)
                                }
                            },
                        )
                    }
                };
                if let Some(value) = new {
                    self.pixels[index] = value;
                }
            }
        }
    }
}

fn random_operation(random: &mut Random, width: u32, height: u32) -> Operation {
    let characters = ['A', 'g', '@', '~', ' ', '\u{7}', '0', '_'];
    match random.below(9) {
        0 | 1 => Operation::Pixel(
            random.position(width),
            random.position(height),
            random.colour(),
        ),
        2..=4 => Operation::Fill(
            Rect {
                x: random.position(width),
                y: random.position(height),
                width: random.extent(width),
                height: random.extent(height),
            },
            random.colour(),
        ),
        5 | 6 => Operation::Scroll(
            Rect {
                x: random.position(width),
                y: random.position(height),
                width: random.extent(width),
                height: random.extent(height),
            },
            match random.below(4) {
                0 => random.below(3) as u32,
                1 => random.extent(height),
                _ => random.below(u64::from(height) + 2) as u32,
            },
            random.colour(),
        ),
        7 => Operation::Glyph(
            random.position(width),
            random.position(height),
            characters[random.below(characters.len() as u64) as usize],
            match random.below(6) {
                0 => 0,
                1 | 2 => 1,
                3 => 2,
                4 => 3,
                _ => u32::MAX - random.below(2) as u32,
            },
            random.colour(),
            random.colour(),
        ),
        _ => Operation::Clear(random.colour()),
    }
}

#[test]
fn drawing_matches_a_model_and_stays_in_the_visible_pixels() {
    let mut random = Random(0x9E37_79B9_7F4A_7C15);
    for round in 0..300 {
        let width = 1 + random.below(40) as u32;
        let height = 1 + random.below(40) as u32;
        let per_line = width + random.below(4) as u32;
        let (format, masks) = FORMATS[random.below(FORMATS.len() as u64) as usize];
        let layout = layout(width, height, per_line, format, masks);
        let slack = random.below(9) as usize;
        let initial: Vec<u8> = (0..layout.size() + slack).map(|_| random.byte()).collect();
        let mut bytes = initial.clone();
        let line_bytes = layout.line_bytes();

        let mut model = Model {
            width,
            height,
            pixels: (0..width * height)
                .map(|i| {
                    pixel_at(
                        &initial,
                        (i / width) as usize * line_bytes + (i % width) as usize * 4,
                    )
                })
                .collect(),
        };
        let mut surface = Surface::new(&mut bytes, layout).unwrap();
        for step in 0..25 {
            let operation = random_operation(&mut random, width, height);
            model.apply(&layout, operation);
            match operation {
                Operation::Pixel(x, y, colour) => surface.set_pixel(x, y, colour),
                Operation::Fill(area, colour) => surface.fill(area, colour),
                Operation::Scroll(area, lines, colour) => surface.scroll_up(area, lines, colour),
                Operation::Glyph(x, y, character, scale, ink, paper) => {
                    surface.draw_glyph(x, y, font::glyph(character), scale, ink, paper)
                }
                Operation::Clear(colour) => surface.clear(colour),
            }
            for y in 0..height {
                for x in 0..width {
                    assert_eq!(
                        surface.pixel(x, y),
                        Some(model.get(x, y)),
                        "round {round} step {step} {operation:?} at ({x}, {y}) on {width}x{height}"
                    );
                }
            }
        }
        // Every byte that is not a visible pixel is as it was: the padding
        // at the end of each line and the slack after the frame buffer.
        for (index, (&now, &was)) in bytes.iter().zip(&initial).enumerate() {
            let (line, column) = (index / line_bytes, index % line_bytes / 4);
            let visible = line < height as usize && column < width as usize;
            if !visible {
                assert_eq!(
                    now, was,
                    "round {round}: byte {index} outside the visible pixels"
                );
            }
        }
    }
}

// ---- Font ----

#[test]
fn every_shape_is_distinct() {
    let mut seen: HashMap<[u8; 16], char> = HashMap::new();
    for character in font::FIRST..=font::LAST {
        let rows = *font::glyph(character).rows();
        if let Some(other) = seen.insert(rows, character) {
            panic!("{other:?} and {character:?} have the same shape");
        }
    }
    assert!(!seen.contains_key(font::replacement().rows()));
    assert_eq!(font::glyph(' ').rows(), &[0; 16]);
    assert_eq!((font::FIRST, font::LAST), ('\u{20}', '\u{7e}'));
}

#[test]
fn characters_without_a_shape_get_the_replacement() {
    for character in [
        '\0',
        '\u{7}',
        '\n',
        '\u{1f}',
        '\u{7f}',
        '\u{80}',
        '\u{e9}',
        '\u{fffd}',
        '\u{1f600}',
    ] {
        assert_eq!(font::glyph(character), font::replacement(), "{character:?}");
    }
    for character in ['\u{20}', 'A', '~'] {
        assert_ne!(font::glyph(character), font::replacement(), "{character:?}");
    }
}

#[test]
fn a_shape_reads_as_drawn() {
    // 'L' in the sheet: a stem in column 1 from row 2 to row 11, and a bar
    // from column 1 to 6 on row 12.
    let mut expected = [0u8; 16];
    for row in &mut expected[2..12] {
        *row = 0b0100_0000;
    }
    expected[12] = 0b0111_1110;
    assert_eq!(font::glyph('L').rows(), &expected);
    assert_eq!(font::glyph('L').row(16), 0);
}

/// The rows of a shape that hold ink.
fn ink_rows(character: char) -> Vec<u32> {
    let glyph = font::glyph(character);
    (0..16).filter(|&row| glyph.row(row) != 0).collect()
}

#[test]
fn shapes_keep_the_font_metrics() {
    let replacement = font::replacement();
    let printable: Vec<char> = (font::FIRST..=font::LAST).collect();
    for &character in printable.iter() {
        let glyph = font::glyph(character);
        // Rows 0 and 1 are empty, and column 0, but for the underscore.
        assert_eq!(
            glyph.row(0) | glyph.row(1),
            0,
            "{character:?} above its cell"
        );
        if character != '_' {
            assert!(
                (0..16).all(|row| !glyph.ink(0, row)),
                "{character:?} in column 0"
            );
        }
    }
    assert!((0..16).all(|row| !replacement.ink(0, row)));

    // Only these go below the baseline.
    let below: String = printable
        .iter()
        .filter(|&&c| ink_rows(c).iter().any(|&row| row > font::BASELINE))
        .collect();
    assert_eq!(below, "(),/;[\\]_gjpqy{|}");

    // Capitals and digits run from the cap height to the baseline.
    for character in ('A'..='Z').chain('0'..='9') {
        let rows = ink_rows(character);
        assert_eq!(
            (rows[0], *rows.last().unwrap()),
            (font::CAP_TOP, font::BASELINE),
            "{character:?}"
        );
    }
    // Lowercase letters stand on the baseline; those without ascenders
    // start at the x-height, those with them at the cap height.
    for character in 'a'..='z' {
        assert!(
            ink_rows(character).contains(&font::BASELINE),
            "{character:?}"
        );
    }
    for character in "acemnorsuvwxz".chars().chain("gpqy".chars()) {
        assert_eq!(ink_rows(character)[0], font::X_HEIGHT_TOP, "{character:?}");
    }
    for character in "bdfhkl".chars() {
        assert_eq!(ink_rows(character)[0], font::CAP_TOP, "{character:?}");
    }
    // Descenders reach the same depth.
    for character in "gjpqy".chars() {
        assert_eq!(*ink_rows(character).last().unwrap(), 15, "{character:?}");
    }
}

// ---- Console ----

const INK: Colour = Colour::rgb(0xE0, 0xE0, 0xE0);
const PAPER: Colour = Colour::rgb(0x10, 0x18, 0x20);
/// What the tests put in the bytes no cell covers before the console
/// starts, to see that nothing but a clear writes there.
const EDGE: Colour = Colour::rgb(0x55, 0x66, 0x77);
const SENTINEL: u8 = 0xC3;

/// A buffer for a console of `columns` by `rows` cells at `scale`, with
/// `extra` pixels to the right and below that no cell covers, and two
/// pixels of padding at the end of each line.
struct Screen {
    layout: Layout,
    bytes: Vec<u8>,
    /// The console's grid, exactly one byte a cell.
    cells: Vec<u8>,
    columns: u32,
    rows: u32,
    scale: u32,
}

impl Screen {
    fn new(columns: u32, rows: u32, scale: u32, extra: (u32, u32)) -> Screen {
        let width = columns * 8 * scale + extra.0;
        let height = rows * 16 * scale + extra.1;
        let layout = layout(width, height, width + 2, BGR, NO_MASKS);
        let mut bytes = vec![SENTINEL; layout.size() + 3];
        Surface::new(&mut bytes, layout).unwrap().clear(EDGE);
        Screen {
            layout,
            bytes,
            cells: vec![0xA5; (columns * rows) as usize],
            columns,
            rows,
            scale,
        }
    }

    fn console(&mut self) -> Console<'_> {
        let surface = Surface::new(&mut self.bytes, self.layout).unwrap();
        let console = Console::new(surface, &mut self.cells, self.scale, INK, PAPER).unwrap();
        assert_eq!(
            (console.columns(), console.rows()),
            (self.columns, self.rows)
        );
        console
    }

    /// Checks that the padding and the bytes after the frame buffer are
    /// untouched.
    fn check_padding(&self) {
        let line = self.layout.line_bytes();
        let visible = self.layout.width() as usize * 4;
        for (index, &byte) in self.bytes.iter().enumerate() {
            if index >= self.layout.size() || index % line >= visible {
                assert_eq!(byte, SENTINEL, "byte {index} outside the visible pixels");
            }
        }
    }
}

/// Every printable shape and the replacement, by their rows.
fn shapes() -> HashMap<[u8; 16], char> {
    let mut shapes: HashMap<[u8; 16], char> = (font::FIRST..=font::LAST)
        .map(|c| (*font::glyph(c).rows(), c))
        .collect();
    shapes.insert(*font::replacement().rows(), '\u{fffd}');
    shapes
}

/// Reads the console's cells back as text, one string a row. Every
/// pixel of a cell must be the ink or the paper colour given, each scaled
/// pixel a square of one colour, and the cell must be a shape of the font.
fn read_grid(
    surface: &Surface,
    columns: u32,
    rows: u32,
    scale: u32,
    ink: Colour,
    paper: Colour,
) -> Vec<String> {
    read_cells(surface, 0..columns, rows, scale, ink, paper)
}

/// [`read_grid`] for some columns only.
fn read_cells(
    surface: &Surface,
    columns: std::ops::Range<u32>,
    rows: u32,
    scale: u32,
    ink: Colour,
    paper: Colour,
) -> Vec<String> {
    let shapes = shapes();
    let (ink, paper) = (surface.layout().encode(ink), surface.layout().encode(paper));
    (0..rows)
        .map(|cell_row| {
            columns
                .clone()
                .map(|cell_column| {
                    let mut rows = [0u8; 16];
                    for row in 0..16 {
                        for column in 0..8 {
                            let mut values = Vec::new();
                            for dy in 0..scale {
                                for dx in 0..scale {
                                    let x = (cell_column * 8 + column) * scale + dx;
                                    let y = (cell_row * 16 + row) * scale + dy;
                                    values.push(surface.pixel(x, y).unwrap());
                                }
                            }
                            assert!(values.iter().all(|&v| v == values[0]));
                            if values[0] == ink {
                                rows[row as usize] |= 0x80 >> column;
                            } else {
                                assert_eq!(values[0], paper, "cell ({cell_column}, {cell_row})");
                            }
                        }
                    }
                    *shapes
                        .get(&rows)
                        .unwrap_or_else(|| panic!("cell ({cell_column}, {cell_row}) is no shape"))
                })
                .collect()
        })
        .collect()
}

/// Writes `text` to a fresh, cleared console and returns its grid, its
/// cursor and the screen.
fn run(columns: u32, rows: u32, text: &str) -> (Vec<String>, (u32, u32), Screen) {
    let mut screen = Screen::new(columns, rows, 1, (5, 7));
    let mut console = screen.console();
    console.clear();
    console.write_str(text).unwrap();
    let cursor = console.cursor();
    let grid = read_grid(console.surface(), columns, rows, 1, INK, PAPER);
    screen.check_padding();
    (grid, cursor, screen)
}

#[test]
fn text_goes_in_cells_and_newline_and_return_move_the_cursor() {
    let (grid, cursor, _) = run(6, 3, "Hi!\nok");
    assert_eq!(grid, ["Hi!   ", "ok    ", "      "]);
    assert_eq!(cursor, (2, 1));
    let (grid, cursor, _) = run(6, 3, "abcd\rXY\n\nz");
    assert_eq!(grid, ["XYcd  ", "      ", "z     "]);
    assert_eq!(cursor, (1, 2));
}

#[test]
fn a_line_wraps_when_a_character_goes_past_the_edge() {
    let (grid, cursor, _) = run(4, 3, "ABCDEFG");
    assert_eq!(grid, ["ABCD", "EFG ", "    "]);
    assert_eq!(cursor, (3, 1));
    // Exactly filling a line leaves the cursor past the edge, and a
    // newline then does not leave an empty line.
    let (grid, cursor, _) = run(4, 3, "ABCD");
    assert_eq!((grid[1].as_str(), cursor), ("    ", (4, 0)));
    let (grid, cursor, _) = run(4, 3, "ABCD\nE");
    assert_eq!(grid, ["ABCD", "E   ", "    "]);
    assert_eq!(cursor, (1, 1));
    // A return past the edge goes back to the start of the same line.
    let (grid, _, _) = run(4, 3, "ABCD\rx");
    assert_eq!(grid, ["xBCD", "    ", "    "]);
}

#[test]
fn tabs_move_to_the_next_multiple_of_eight() {
    let (grid, cursor, _) = run(20, 2, "a\tb\tc\t");
    assert_eq!(grid[0], "a       b       c   ");
    // The third tab has no stop left and goes to the edge.
    assert_eq!(cursor, (20, 0));
    let (grid, cursor, _) = run(20, 2, "\t\tx");
    assert_eq!(
        (grid[0].as_str(), cursor),
        ("                x   ", (17, 0))
    );
    // A tab draws nothing over what is there.
    let (grid, _, _) = run(12, 2, "abcdefghijk\r\tX");
    assert_eq!(grid[0], "abcdefghXjk ");
    // At the edge a tab stays there, and the next character wraps.
    let (grid, cursor, _) = run(12, 2, "abcdefghij\tY\tZ");
    assert_eq!(grid, ["abcdefghij  ", "Y       Z   "]);
    assert_eq!(cursor, (9, 1));
}

#[test]
fn the_bottom_line_scrolls_and_the_new_line_is_background() {
    let (grid, cursor, mut screen) = run(4, 3, "1\n22\n333\n4444\n5");
    assert_eq!(grid, ["333 ", "4444", "5   "]);
    assert_eq!(cursor, (1, 2));
    // Wrapping on the bottom line scrolls too.
    let (grid, cursor, _) = run(3, 2, "abcdefgh");
    assert_eq!(grid, ["def", "gh "]);
    assert_eq!(cursor, (2, 1));

    // A new console on the same screen, not cleared, knows none of its
    // cells. It starts at the top: the third newline scrolls, and draws
    // every cell it moves as the background, the new bottom row too,
    // where reading the pixels would have moved "4444" and "5" up. The
    // edges below and right of the grid keep what the clear left there.
    let mut console = screen.console();
    console.write_str("\n\n").unwrap();
    assert_eq!(
        read_grid(console.surface(), 4, 3, 1, INK, PAPER),
        ["333 ", "4444", "5   "]
    );
    console.write_str("\n").unwrap();
    let surface = console.surface();
    let paper = surface.layout().encode(PAPER);
    for y in 0..surface.height() {
        for x in 0..surface.width() {
            assert_eq!(surface.pixel(x, y), Some(paper), "pixel ({x}, {y})");
        }
    }
    screen.check_padding();
}

#[test]
fn a_scroll_draws_the_moved_rows_from_the_grid_not_from_the_pixels() {
    let mut screen = Screen::new(4, 2, 1, (0, 0));
    let mut console = screen.console();
    console.clear();
    console.write_str("abcd\nefgh").unwrap();
    // The bottom row's pixels changed behind the console's back: a scroll
    // that read the frame buffer would move them up.
    console.surface_mut().fill(
        Rect {
            x: 0,
            y: 16,
            width: 32,
            height: 16,
        },
        EDGE,
    );
    console.write_str("\n").unwrap();
    assert_eq!(
        read_grid(console.surface(), 4, 2, 1, INK, PAPER),
        ["efgh", "    "]
    );
}

#[test]
fn scrolling_leaves_the_edges_outside_the_grid_alone() {
    // A height that is not a multiple of the cell height: 2 rows of 16
    // and 7 lines over, and 5 columns over at the right. The console is
    // not cleared, so the edges keep the colour the screen started with.
    let mut screen = Screen::new(3, 2, 1, (5, 7));
    let mut console = screen.console();
    console.write_str("abc\ndef\nghi\njk").unwrap();
    assert_eq!(
        read_grid(console.surface(), 3, 2, 1, INK, PAPER),
        ["ghi", "jk "]
    );
    let surface = console.surface();
    let edge = surface.layout().encode(EDGE);
    for y in 0..surface.height() {
        for x in 0..surface.width() {
            if x >= 24 || y >= 32 {
                assert_eq!(surface.pixel(x, y), Some(edge), "({x}, {y})");
            }
        }
    }
    screen.check_padding();
}

#[test]
fn clearing_fills_everything_blanks_the_grid_and_homes_the_cursor() {
    let (_, _, mut screen) = run(5, 2, "hello\nthere");
    let blue = Colour::rgb(0, 0, 0x80);
    let surface = Surface::new(&mut screen.bytes, screen.layout).unwrap();
    let mut console = Console::new(surface, &mut screen.cells, 1, INK, blue).unwrap();
    console.write_str("x\ny").unwrap();
    assert_eq!(console.cursor(), (1, 1));
    console.clear();
    assert_eq!(console.cursor(), (0, 0));
    let surface = console.surface();
    let value = surface.layout().encode(blue);
    for y in 0..surface.height() {
        for x in 0..surface.width() {
            assert_eq!(surface.pixel(x, y), Some(value));
        }
    }
    // The grid is blank after a clear: the same characters in the same
    // cells are drawn again.
    console.write_str("x\ny").unwrap();
    assert_eq!(
        read_grid(console.surface(), 5, 2, 1, INK, blue),
        ["x    ", "y    "]
    );
    screen.check_padding();
}

#[test]
fn a_console_draws_in_the_colours_it_was_made_with() {
    let mut screen = Screen::new(4, 2, 1, (3, 2));
    let (green, black) = (Colour::rgb(0, 0xFF, 0), Colour::rgb(0, 0, 0));
    let surface = Surface::new(&mut screen.bytes, screen.layout).unwrap();
    let mut console = Console::new(surface, &mut screen.cells, 1, green, black).unwrap();
    console.clear();
    console.write_str("ab\ncd\nef").unwrap();
    assert_eq!(
        read_grid(console.surface(), 4, 2, 1, green, black),
        ["cd  ", "ef  "]
    );
}

/// Fills the cell at `column`, `row` (scale 1) with [`EDGE`], behind the
/// console's back.
fn spoil(console: &mut Console, column: u32, row: u32) {
    console.surface_mut().fill(
        Rect {
            x: column * 8,
            y: row * 16,
            width: 8,
            height: 16,
        },
        EDGE,
    );
}

/// Whether the cell at `column`, `row` (scale 1) is all [`EDGE`].
fn spoiled(console: &Console, column: u32, row: u32) -> bool {
    let edge = console.surface().layout().encode(EDGE);
    (0..16).all(|dy| {
        (0..8).all(|dx| console.surface().pixel(column * 8 + dx, row * 16 + dy) == Some(edge))
    })
}

#[test]
fn a_cell_that_shows_its_character_already_is_not_drawn_again() {
    let mut screen = Screen::new(3, 2, 1, (0, 0));
    let mut console = screen.console();
    console.clear();
    console.write_str("ab\nab").unwrap();
    // The same character again: nothing drawn. Another: drawn.
    spoil(&mut console, 0, 1);
    spoil(&mut console, 1, 1);
    console.write_str("\rax").unwrap();
    assert!(spoiled(&console, 0, 1));
    assert!(!spoiled(&console, 1, 1));
    // A scroll moves "ab" over "ab": cells 0 and 1 of the top row keep
    // their characters and are not drawn; the third, blank over blank,
    // neither. The bottom row is drawn where it was not blank.
    spoil(&mut console, 0, 0);
    spoil(&mut console, 2, 0);
    spoil(&mut console, 2, 1);
    console.write_str("\n").unwrap();
    assert!(spoiled(&console, 0, 0));
    assert!(spoiled(&console, 2, 0));
    assert!(spoiled(&console, 2, 1));
    assert!(!spoiled(&console, 1, 0));
    assert!(!spoiled(&console, 0, 1) && !spoiled(&console, 1, 1));
    console.write_str("\n").unwrap();
    assert!(!spoiled(&console, 0, 0) && !spoiled(&console, 1, 0));
}

#[test]
fn scrolling_by_many_rows_keeps_the_last_lines() {
    let (grid, cursor, _) = run(5, 3, "l1\nl2\nl3\nl4\nl5\nl6\nl7\nl8\nl9\nlast!");
    assert_eq!(grid, ["l8   ", "l9   ", "last!"]);
    assert_eq!(cursor, (5, 2));
    // A hundred newlines blank the screen; a line three rows long, after
    // them, wraps and scrolls on its own.
    let text = format!("abc\n{}{}", "\n".repeat(100), "0123456789abcdefghij");
    let (grid, cursor, _) = run(5, 3, &text);
    assert_eq!(grid, ["56789", "abcde", "fghij"]);
    assert_eq!(cursor, (5, 2));
    let (grid, cursor, _) = run(5, 3, &format!("{text}!"));
    assert_eq!(grid, ["abcde", "fghij", "!    "]);
    assert_eq!(cursor, (1, 2));
    // One row: every line scrolls.
    let (grid, _, _) = run(4, 1, "abcdefgh\nij");
    assert_eq!(grid, ["ij  "]);
}

#[test]
fn the_grid_covers_every_column_and_the_rows_that_fit() {
    assert_eq!(covered(160, 50, 32768), (160, 50));
    assert_eq!(covered(160, 50, 8000), (160, 50));
    assert_eq!(covered(160, 50, 7999), (160, 49));
    assert_eq!(covered(160, 50, 160), (160, 1));
    assert_eq!(covered(160, 50, 159), (159, 1));
    assert_eq!(covered(160, 50, 1), (1, 1));
    assert_eq!(covered(160, 50, 0), (0, 0));
    assert_eq!(covered(2048, 1024, 32768), (2048, 16));
    assert_eq!(covered(1, 1, usize::MAX), (1, 1));
    assert_eq!(covered(u32::MAX, u32::MAX, usize::MAX), (u32::MAX, 1));
    // Cells are counted up to `u32::MAX`, so that no index into the grid
    // overflows.
    assert_eq!(covered(3, 1 << 31, 1 << 33), (3, u32::MAX / 3));
}

#[test]
fn a_grid_smaller_than_the_screen_uses_the_part_it_covers() {
    let blank = || vec!["      ".to_string(); 4];
    // 6 by 4 cells and a grid of 13: all six columns, two rows. Text
    // wraps at the sixth column and scrolls at the second row; the rows
    // below stay as the clear left them.
    let mut screen = Screen::new(6, 4, 1, (2, 3));
    let mut cells = vec![0; 13];
    let surface = Surface::new(&mut screen.bytes, screen.layout).unwrap();
    let mut console = Console::new(surface, &mut cells, 1, INK, PAPER).unwrap();
    assert_eq!((console.columns(), console.rows()), (6, 2));
    console.clear();
    console.write_str("abcdefgh\nij\nkl").unwrap();
    let mut expected = blank();
    expected[0] = "ij    ".into();
    expected[1] = "kl    ".into();
    assert_eq!(read_grid(console.surface(), 6, 4, 1, INK, PAPER), expected);
    assert_eq!(console.cursor(), (2, 1));
    screen.check_padding();
    // A grid smaller than one row: that many columns of the top row.
    let mut cells = vec![0; 4];
    let surface = Surface::new(&mut screen.bytes, screen.layout).unwrap();
    let mut console = Console::new(surface, &mut cells, 1, INK, PAPER).unwrap();
    assert_eq!((console.columns(), console.rows()), (4, 1));
    console.clear();
    console.write_str("abcdef").unwrap();
    let mut expected = blank();
    expected[0] = "ef    ".into();
    assert_eq!(read_grid(console.surface(), 6, 4, 1, INK, PAPER), expected);
    // A grid of no cells is refused.
    let surface = Surface::new(&mut screen.bytes, screen.layout).unwrap();
    assert_eq!(
        Console::new(surface, &mut [], 1, INK, PAPER).map(|_| ()),
        Err(Error::NoCells)
    );
}

#[test]
fn a_new_console_forgets_what_its_grid_held() {
    // A grid lent again still holds the last console's characters; the
    // new console must not take them for what the screen shows.
    let mut screen = Screen::new(2, 1, 1, (0, 0));
    let mut console = screen.console();
    console.clear();
    console.write_str("ab").unwrap();
    Surface::new(&mut screen.bytes, screen.layout)
        .unwrap()
        .clear(EDGE);
    let mut console = screen.console();
    console.write_str("ab").unwrap();
    assert_eq!(read_grid(console.surface(), 2, 1, 1, INK, PAPER), ["ab"]);
}

/// Writes `text` to a cleared console and to a cleared [`ReadingConsole`]
/// on screens of the same shape, a form feed standing for a clear of
/// both, and asserts that every byte of the two buffers, padding
/// included, and the two cursors are the same.
fn same_as_reading(
    columns: u32,
    rows: u32,
    scale: u32,
    extra: (u32, u32),
    spare: usize,
    text: &str,
) {
    let mut kept = Screen::new(columns, rows, scale, extra);
    let mut read = Screen::new(columns, rows, scale, extra);
    let mut cells = vec![0x5A; (columns * rows) as usize + spare];
    let surface = Surface::new(&mut kept.bytes, kept.layout).unwrap();
    let mut console = Console::new(surface, &mut cells, scale, INK, PAPER).unwrap();
    let surface = Surface::new(&mut read.bytes, read.layout).unwrap();
    let mut reference = ReadingConsole::new(surface, scale, INK, PAPER).unwrap();
    console.clear();
    reference.clear();
    for character in text.chars() {
        if character == '\u{c}' {
            console.clear();
            reference.clear();
        } else {
            console.write_char(character);
            reference.write_char(character);
        }
    }
    assert_eq!(
        console.cursor(),
        reference.cursor(),
        "{columns} by {rows} at {scale}: {text:?}"
    );
    if let Some(at) = (0..kept.bytes.len()).find(|&at| kept.bytes[at] != read.bytes[at]) {
        let line = kept.layout.line_bytes();
        panic!(
            "{columns} by {rows} at {scale}, extra {extra:?}: byte {at} (line {}, pixel {}) \
             differs from the reading console's after {text:?}",
            at / line,
            at % line / 4
        );
    }
}

#[test]
fn the_picture_is_the_one_a_reading_scroll_gives_for_chosen_texts() {
    for text in [
        "",
        "one line",
        "a\nb\nc\nd\ne\nf\ng",
        "BISMUTH KERNEL A\nBISMUTH KERNEL B\nBISMUTH KERNEL CC\nBISMUTH KERNEL D\nBISMUTH",
        "a line longer than a row wraps, and wraps again, and scrolls twice or more\n",
        "exactly\nfills\n\n\n\nthen\tsome\ttabs\r\rover\u{e9}\u{7}\n",
        "x\u{c}after a clear\nthe grid\nis blank\nagain\n",
    ] {
        same_as_reading(7, 3, 1, (3, 5), 0, text);
        same_as_reading(7, 3, 2, (0, 0), 5, text);
        same_as_reading(1, 1, 1, (1, 1), 0, text);
    }
}

#[test]
fn the_picture_is_the_one_a_reading_scroll_gives_over_random_input() {
    let mut random = Random(0x5EED_0F6E_1D00);
    let alphabet = [
        'a', 'B', '7', ' ', ' ', '.', '\n', '\n', '\n', '\r', '\t', '\u{7}', '\u{e9}', '\u{c}',
    ];
    for _ in 0..400 {
        let columns = 1 + random.below(12) as u32;
        let rows = 1 + random.below(6) as u32;
        let scale = 1 + random.below(2) as u32;
        let extra = (random.below(8) as u32, random.below(16) as u32);
        let spare = random.below(3) as usize * random.below(40) as usize;
        // Runs of one character make cells that keep their character
        // across a scroll as well as cells that change.
        let mut text = String::new();
        while text.len() < random.below(300) as usize {
            let character = alphabet[random.below(alphabet.len() as u64) as usize];
            let run = if character == '\u{c}' {
                1
            } else {
                1 + random.below(4)
            };
            for _ in 0..run {
                text.push(character);
            }
        }
        same_as_reading(columns, rows, scale, extra, spare, &text);
    }
}

#[test]
fn anything_without_a_shape_takes_one_cell_of_replacement() {
    // A bell, DEL, an accented letter (two bytes of UTF-8) and an emoji
    // (four bytes): one cell each.
    let (grid, cursor, _) = run(8, 1, "a\u{7}\u{7f}\u{e9}\u{1f600}b");
    assert_eq!(grid, ["a\u{fffd}\u{fffd}\u{fffd}\u{fffd}b  "]);
    assert_eq!(cursor, (6, 0));
    // A letter and a combining accent are two characters: two cells.
    let (grid, _, _) = run(4, 1, "e\u{301}");
    assert_eq!(grid, ["e\u{fffd}  "]);
}

#[test]
fn the_console_is_written_through_the_formatting_machinery() {
    let mut screen = Screen::new(12, 2, 1, (0, 0));
    let mut console = screen.console();
    console.clear();
    write!(console, "{} + {} = {}", 2, 40, 2 + 40).unwrap();
    core::fmt::Write::write_char(&mut console, '!').unwrap();
    assert_eq!(
        read_grid(console.surface(), 12, 2, 1, INK, PAPER)[0],
        "2 + 40 = 42!"
    );
}

#[test]
fn a_scaled_console_draws_every_pixel_as_a_square() {
    let mut screen = Screen::new(3, 2, 3, (2, 1));
    let mut console = screen.console();
    console.clear();
    console.write_str("Ag\n\u{1}q?").unwrap();
    assert_eq!(
        read_grid(console.surface(), 3, 2, 3, INK, PAPER),
        ["Ag ", "\u{fffd}q?"]
    );
    // A fourth character on the bottom line wraps and scrolls.
    console.write_str("x").unwrap();
    assert_eq!(
        read_grid(console.surface(), 3, 2, 3, INK, PAPER),
        ["\u{fffd}q?", "x  "]
    );
    console.write_str("\n").unwrap();
    assert_eq!(
        read_grid(console.surface(), 3, 2, 3, INK, PAPER),
        ["x  ", "   "]
    );
    screen.check_padding();
}

#[test]
fn a_console_needs_a_scale_and_room_for_one_cell() {
    let console = |width, height, scale| {
        let layout = layout(width, height, width, RGB, NO_MASKS);
        let mut bytes = vec![0; layout.size()];
        let surface = Surface::new(&mut bytes, layout).unwrap();
        let mut cells = vec![0; 240 * 67];
        Console::new(surface, &mut cells, scale, INK, PAPER).map(|c| (c.columns(), c.rows()))
    };
    assert_eq!(console(8, 16, 1), Ok((1, 1)));
    assert_eq!(console(1920, 1080, 1), Ok((240, 67)));
    assert_eq!(console(3840, 2160, 2), Ok((240, 67)));
    assert_eq!(console(8, 16, 0), Err(Error::ZeroScale));
    assert_eq!(console(7, 16, 1), Err(Error::SurfaceTooSmall));
    assert_eq!(console(8, 15, 1), Err(Error::SurfaceTooSmall));
    assert_eq!(console(16, 32, 3), Err(Error::SurfaceTooSmall));
    // A scale whose cell does not fit in 32 bits.
    assert_eq!(console(8, 16, u32::MAX / 4), Err(Error::SurfaceTooSmall));
    assert_eq!(console(8, 16, u32::MAX), Err(Error::SurfaceTooSmall));
}

#[test]
fn a_reading_console_needs_a_scale_and_room_for_one_cell() {
    let console = |width, height, scale| {
        let layout = layout(width, height, width, RGB, NO_MASKS);
        let mut bytes = vec![0; layout.size()];
        let surface = Surface::new(&mut bytes, layout).unwrap();
        ReadingConsole::new(surface, scale, INK, PAPER).map(|c| c.size())
    };
    // These expectations do not come from Console: the reference must
    // refuse invalid inputs independently of the implementation it checks.
    assert_eq!(console(8, 16, 0), Err(Error::ZeroScale));
    for scale in [1, 2, 3] {
        assert_eq!(console(8 * scale, 16 * scale, scale), Ok((1, 1)));
        assert_eq!(
            console(8 * scale - 1, 16 * scale, scale),
            Err(Error::SurfaceTooSmall)
        );
        assert_eq!(
            console(8 * scale, 16 * scale - 1, scale),
            Err(Error::SurfaceTooSmall)
        );
    }
    // Immediately below and above overflow of the height and width,
    // and the largest scale, without allocating a giant surface.
    for scale in [
        u32::MAX / 16,
        u32::MAX / 16 + 1,
        u32::MAX / 8,
        u32::MAX / 8 + 1,
        // Both dimensions would wrap back to an 8-by-16 cell.
        u32::MAX / 8 + 2,
        u32::MAX,
    ] {
        assert_eq!(console(8, 16, scale), Err(Error::SurfaceTooSmall));
    }
}

#[test]
fn wrapping_and_scrolling_preserve_pixels_outside_a_reduced_grid() {
    for scale in [1, 2] {
        // Thirteen bytes cover two full rows with one unused byte;
        // four cover only part of the first row. Both leave full cells
        // below the grid; the latter also leaves full cells beside it.
        for (held, columns, rows) in [(13, 6, 2), (4, 4, 1)] {
            let mut screen = Screen::new(6, 4, scale, (2, 3));
            let mut cells = vec![0; held];
            let surface = Surface::new(&mut screen.bytes, screen.layout).unwrap();
            let mut console = Console::new(surface, &mut cells, scale, INK, PAPER).unwrap();
            assert_eq!((console.columns(), console.rows()), (columns, rows));
            // Do not clear: blank overdraw would be invisible on PAPER.
            let edge = screen.layout.encode(EDGE);
            assert_ne!(edge, screen.layout.encode(PAPER));
            for _ in 0..4 {
                // More than two rows, by wrapping and by explicit newline.
                console.write_str("abcdefghijklmnop\nqrstuvwxyz\n").unwrap();
                let surface = console.surface();
                for y in 0..surface.height() {
                    for x in 0..surface.width() {
                        if x >= columns * 8 * scale || y >= rows * 16 * scale {
                            assert_eq!(
                                surface.pixel(x, y),
                                Some(edge),
                                "scale {scale}, grid {columns}x{rows}, pixel ({x}, {y})"
                            );
                        }
                    }
                }
            }
            screen.check_padding();
        }
    }
}
/// The console as a grid of characters, for the random test.
struct TextModel {
    columns: usize,
    cells: Vec<Vec<char>>,
    column: usize,
    row: usize,
}

impl TextModel {
    fn new(columns: usize, rows: usize) -> TextModel {
        TextModel {
            columns,
            cells: vec![vec![' '; columns]; rows],
            column: 0,
            row: 0,
        }
    }

    fn down(&mut self) {
        if self.row + 1 < self.cells.len() {
            self.row += 1;
        } else {
            self.cells.remove(0);
            self.cells.push(vec![' '; self.columns]);
        }
    }

    fn write(&mut self, character: char) {
        match character {
            '\n' => {
                self.column = 0;
                self.down();
            }
            '\r' => self.column = 0,
            '\t' => self.column = ((self.column / 8 + 1) * 8).min(self.columns),
            other => {
                if self.column == self.columns {
                    self.column = 0;
                    self.down();
                }
                let shown = if (' '..='~').contains(&other) {
                    other
                } else {
                    '\u{fffd}'
                };
                self.cells[self.row][self.column] = shown;
                self.column += 1;
            }
        }
    }
}

#[test]
fn the_console_matches_a_text_model_over_random_input() {
    let mut random = Random(0x0123_4567_89AB_CDEF);
    let alphabet = [
        'a', 'Z', '5', ' ', '\n', '\n', '\r', '\t', '\t', '\u{7}', '\u{e9}',
    ];
    for round in 0..150 {
        let columns = 1 + random.below(19) as u32;
        let rows = 1 + random.below(5) as u32;
        let mut screen = Screen::new(
            columns,
            rows,
            1,
            (random.below(8) as u32, random.below(16) as u32),
        );
        let mut console = screen.console();
        console.clear();
        let mut model = TextModel::new(columns as usize, rows as usize);
        let length = random.below(120);
        let text: String = (0..length)
            .map(|_| alphabet[random.below(alphabet.len() as u64) as usize])
            .collect();
        for character in text.chars() {
            console.write_char(character);
            model.write(character);
        }
        let expected: Vec<String> = model.cells.iter().map(|r| r.iter().collect()).collect();
        assert_eq!(
            read_grid(console.surface(), columns, rows, 1, INK, PAPER),
            expected,
            "round {round}: {text:?}"
        );
        assert_eq!(
            console.cursor(),
            (model.column as u32, model.row as u32),
            "round {round}"
        );
        screen.check_padding();
    }
}

// ---- The stored rendering and the picture ----

/// The sample: every printable character, a tab, characters without a
/// shape, a line the boot prints and a sentence.
const SAMPLE: &str = concat!(
    " !\"#$%&'()*+,-./0123456789:;<=>?@ABCDEFGHIJKLMNOPQRSTUVWXYZ[\\]^_`",
    "abcdefghijklmnopqrstuvwxyz{|}~\n",
    "a\tb\tc\u{7}\u{e9}\r\n",
    "BISMUTH BOOT OK\n",
    "Sphinx of black quartz, judge my vow.\n",
    "0O 1lI| 5S 2Z 8B rn m ;:,.",
);

const SAMPLE_COLUMNS: u32 = 32;
const SAMPLE_ROWS: u32 = 8;

/// The sample drawn on a 32 by 8 cell console, as text: `#` for an ink
/// pixel, `.` for a paper one, a line of text per line of pixels.
fn sample_rendering() -> String {
    let mut screen = Screen::new(SAMPLE_COLUMNS, SAMPLE_ROWS, 1, (0, 0));
    let mut console = screen.console();
    console.clear();
    console.write_str(SAMPLE).unwrap();
    let surface = console.surface();
    let (ink, paper) = (surface.layout().encode(INK), surface.layout().encode(PAPER));
    let mut text = String::new();
    for y in 0..surface.height() {
        for x in 0..surface.width() {
            let value = surface.pixel(x, y).unwrap();
            text.push(match value {
                v if v == ink => '#',
                v if v == paper => '.',
                other => panic!("pixel ({x}, {y}) is {other:#x}, neither ink nor paper"),
            });
        }
        text.push('\n');
    }
    text
}

/// The stored rendering is the pixels as text rather than a hash, so that
/// when a shape changes on purpose the difference in the pull request
/// shows which one and how. Set `BISMUTH_UPDATE_SAMPLE=1` to store a new
/// rendering after such a change.
#[test]
fn the_sample_renders_as_stored() {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/sample.txt");
    let rendered = sample_rendering();
    if std::env::var_os("BISMUTH_UPDATE_SAMPLE").is_some_and(|v| !v.is_empty() && v != "0") {
        std::fs::write(path, &rendered).unwrap();
    }
    let stored = std::fs::read_to_string(path)
        .unwrap_or_else(|e| panic!("cannot read {path}: {e}"))
        .replace('\r', "");
    for (y, (now, was)) in rendered.lines().zip(stored.lines()).enumerate() {
        if let Some(x) = now.chars().zip(was.chars()).position(|(a, b)| a != b) {
            panic!(
                "the rendering differs from {path} at pixel ({x}, {y}), in cell ({}, {})",
                x / 8,
                y / 16
            );
        }
    }
    assert_eq!(
        rendered.lines().count(),
        stored.lines().count(),
        "line count"
    );
    assert_eq!(rendered, stored);
    assert_eq!(stored.lines().count(), (SAMPLE_ROWS * 16) as usize);
}

/// Writes a picture of the font for a person to look at, as a binary PPM
/// file at `target/display-sample.ppm`: every character and a few lines of
/// text, light on dark, at the font's size and at twice it. Run it with
/// `cargo test --package bismuth-display -- --ignored picture`.
#[test]
#[ignore = "writes a file for a person to look at"]
fn picture() {
    const WIDTH: u32 = 848;
    const HEIGHT: u32 = 640;
    let text = concat!(
        " !\"#$%&'()*+,-./0123456789:;<=>?@ABCDEFGHIJKLMNOPQRSTUVWXYZ[\\]^_`",
        "abcdefghijklmnopqrstuvwxyz{|}~\n",
        "\n",
        "BISMUTH BOOT OK\n",
        "BISMUTH KERNEL FILE OK entry=0xffffffff80001190 segments=2\n",
        "BISMUTH KERNEL TABLES OK\n",
        "BISMUTH KERNEL MEMORY regions=12 usable=32213 kernel=6\n",
        "BISMUTH KERNEL OK\n",
        "\n",
        "The quick brown fox jumps over the lazy dog; 0O 1lI| 5S 2Z 8B rn m.\n",
        "Pack my box with five dozen liquor jugs. (It's \"fine\" -- {really}!)\n",
        "if (a[i] <= b) { x = y * 2 + z % 3; } // ~/path_to/file.rs @ #42 $5 & ^\n",
        "tab:\t|\t|\t| no shape: <\u{7}> <\u{e9}> <\u{7f}>",
    );
    let background = Colour::rgb(0x12, 0x16, 0x1E);
    let foreground = Colour::rgb(0xE4, 0xE6, 0xEA);
    let whole = layout(WIDTH, HEIGHT, WIDTH, BGR, NO_MASKS);
    let mut bytes = vec![0u8; whole.size()];
    Surface::new(&mut bytes, whole).unwrap().clear(background);
    // Two consoles on windows of the same frame buffer: a window is a
    // layout with the full line length and a smaller width.
    let doubled = concat!(
        " !\"#$%&'()*+,-./0123456789:;<=>?@ABCDEFGHIJKLMNOPQRSTUVWXYZ[\\]^_`",
        "abcdefghijklmnopqrstuvwxyz{|}~\n",
        "\n",
        "BISMUTH KERNEL OK\n",
        "The quick brown fox jumps over the lazy dog.\n",
        "0O 1lI| 5S 2Z 8B rn m (x) [y] {z} \"q\" 'a' `b`\n",
        "a,b;c:d.e!f?g_h-i+j=k*l/m\\n<o>p#q$r%s&t@u^v~w|",
    );
    for (top, lines, scale, text) in [(8u32, 13u32, 1u32, text), (232, 24, 2, doubled)] {
        let start = (top * WIDTH + 8) as usize * 4;
        let window = layout(WIDTH - 16, lines * 16, WIDTH, BGR, NO_MASKS);
        let surface = Surface::new(&mut bytes[start..], window).unwrap();
        let mut cells = vec![0; 104 * 24];
        let mut console = Console::new(surface, &mut cells, scale, foreground, background).unwrap();
        console.clear();
        console.write_str(text).unwrap();
    }
    let mut ppm = format!("P6\n{WIDTH} {HEIGHT}\n255\n").into_bytes();
    for pixel in bytes.chunks_exact(4) {
        ppm.extend([pixel[2], pixel[1], pixel[0]]);
    }
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../target/display-sample.ppm");
    std::fs::write(path, ppm).unwrap();
}
