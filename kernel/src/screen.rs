//! What the kernel decides about the screen, apart from the mapping and
//! the drawing (`docs/kernel.md`, "The screen"): which display modes it
//! draws into (the `display` library's check of the firmware's mode), the
//! console's scale and colours, how many table frames the frame buffer's
//! mapping takes from where the device area stands, the buffer that keeps
//! what was printed before the screen was ready, and the lines.
//!
//! This file has no hardware code, so `xtask` also compiles it on the
//! development machine (with `#[path]`): its tests run there, and the boot
//! test renders the kernel's lines with the same scale and colours to
//! compare with QEMU's screen.

// The boot test uses only some of it.
#![cfg_attr(not(target_os = "none"), allow(dead_code))]

use bismuth_display::{Colour, Error as DisplayError, Layout, ModeInformation, PixelFormat};
use bismuth_handoff::Display;

/// The colour of text: a light grey, bright enough to read at the font's
/// one-pixel strokes and not the full white that glares on a dark ground.
pub const FOREGROUND: Colour = Colour::rgb(0xE0, 0xE0, 0xE0);
/// The colour behind it: a very dark blue-grey, nearly black.
pub const BACKGROUND: Colour = Colour::rgb(0x10, 0x18, 0x20);

/// The fewest columns of cells the scale may leave: the kernel's longest
/// lines are about 140 characters, and 100 keeps most of them on one line.
pub const LEAST_COLUMNS: u32 = 100;
/// The fewest rows of cells the scale may leave.
pub const LEAST_ROWS: u32 = 30;

/// The console's scale for a screen of `width` by `height` pixels: the
/// largest whole number that still leaves at least [`LEAST_COLUMNS`] by
/// [`LEAST_ROWS`] cells of the font's 8 by 16 pixels, and at least 1. At
/// 1280 by 800 that is 1 (160 by 50 cells), at 1920 by 1080 it is 2 (120
/// by 33), at 3840 by 2160 it is 4.
pub fn scale_for(width: u32, height: u32) -> u32 {
    let cell = |least: u32, size: u32| least.saturating_mul(size);
    let by_width = width / cell(LEAST_COLUMNS, bismuth_display::font::CELL_WIDTH);
    let by_height = height / cell(LEAST_ROWS, bismuth_display::font::CELL_HEIGHT);
    by_width.min(by_height).max(1)
}

/// A mode the kernel can draw into, with what the console makes of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Checked {
    /// The firmware's description, read from its 36 bytes.
    pub mode: ModeInformation,
    /// The layout the library checked it into.
    pub layout: Layout,
    /// The console's scale.
    pub scale: u32,
}

impl Checked {
    /// Cells in a line and lines of cells at the console's scale.
    pub fn cells(&self) -> (u32, u32) {
        let cell_width = bismuth_display::font::CELL_WIDTH.saturating_mul(self.scale);
        let cell_height = bismuth_display::font::CELL_HEIGHT.saturating_mul(self.scale);
        (
            self.layout.width().checked_div(cell_width).unwrap_or(0),
            self.layout.height().checked_div(cell_height).unwrap_or(0),
        )
    }
}

/// Why the kernel does not draw on the screen, apart from the mapping's own
/// refusals (`space::DeviceError`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScreenError {
    /// The `display` library refused the mode, or the console the screen.
    Mode(DisplayError),
    /// The mapping took this many table frames, not the number its place
    /// in the device area calls for.
    Frames {
        /// The frames taken.
        taken: u64,
        /// The frames [`table_frames`] expected.
        expected: u64,
    },
}

/// Checks the display the hand-off gives with the `display` library: the
/// mode must be one it draws into and the frame buffer as large as the mode
/// needs; then picks the scale, and refuses a screen smaller than one cell.
pub fn check(display: &Display) -> Result<Checked, ScreenError> {
    let mode = ModeInformation::read(&display.mode).map_err(ScreenError::Mode)?;
    let layout = mode.layout(display.size).map_err(ScreenError::Mode)?;
    let checked = Checked {
        mode,
        layout,
        scale: scale_for(layout.width(), layout.height()),
    };
    match checked.cells() {
        (0, _) | (_, 0) => Err(ScreenError::Mode(DisplayError::SurfaceTooSmall)),
        _ => Ok(checked),
    }
}

/// The bytes one 4 KiB last-level table maps, one directory, and one
/// directory-pointer table (SDM vol. 3A ch. 4, "4-Level Paging and 5-Level
/// Paging").
const TABLE_SPANS: [u64; 3] = [1 << 21, 1 << 30, 1 << 39];

/// How many table frames mapping `length` bytes at `start` in the device
/// area takes, when everything from `area_start` up to `start` has been
/// handed out and mapped before and nothing after it: one last-level
/// table, directory and directory-pointer table for each 2 MiB, 1 GiB and
/// 512 GiB the new range touches that no earlier mapping touched. The
/// area is handed out upward from its start, so the earlier mappings are
/// exactly the addresses below `start`. The top-level table is the
/// kernel's own and is never taken here. An empty range takes none.
pub fn table_frames(area_start: u64, start: u64, length: u64) -> u64 {
    let Some(last) = length.checked_sub(1).and_then(|n| start.checked_add(n)) else {
        return 0;
    };
    TABLE_SPANS
        .iter()
        .map(|&span| {
            let touched = (last / span).saturating_sub(start / span).saturating_add(1);
            // The span holding `start` already has its table if an earlier
            // mapping reached into it.
            let shared = start > area_start && (start - 1) / span == start / span;
            touched.saturating_sub(u64::from(shared))
        })
        .sum()
}

/// How many bytes printed before the screen was ready are kept, to be
/// drawn once it is: the kernel's lines up to the screen's take about
/// 900.
pub const EARLY_BYTES: usize = 2048;

/// What was printed before the screen was ready: the first
/// [`EARLY_BYTES`] bytes, and how many more there were, which are not
/// kept.
#[derive(Debug)]
pub struct Early {
    bytes: [u8; EARLY_BYTES],
    length: usize,
    lost: u64,
}

impl Early {
    /// Nothing kept yet.
    pub const fn new() -> Early {
        Early {
            bytes: [0; EARLY_BYTES],
            length: 0,
            lost: 0,
        }
    }

    /// Keeps as much of `text` as fits, whole characters only, and counts
    /// the bytes of the rest.
    pub fn push(&mut self, text: &str) {
        let room = EARLY_BYTES.saturating_sub(self.length);
        let mut kept = text.len().min(room);
        while !text.is_char_boundary(kept) {
            kept = kept.saturating_sub(1);
        }
        if let (Some(target), Some(source)) = (
            self.bytes
                .get_mut(self.length..self.length.saturating_add(kept)),
            text.as_bytes().get(..kept),
        ) {
            target.copy_from_slice(source);
            self.length = self.length.saturating_add(kept);
        }
        self.lost = self
            .lost
            .saturating_add(text.len().saturating_sub(kept) as u64);
    }

    /// What was kept.
    pub fn text(&self) -> &str {
        let bytes = self.bytes.get(..self.length).unwrap_or_default();
        core::str::from_utf8(bytes).unwrap_or_default()
    }

    /// How many bytes were kept and how many were not.
    pub fn counts(&self) -> (u64, u64) {
        (self.length as u64, self.lost)
    }
}

/// What the kernel reports once the screen is in use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Report {
    /// The mode and the console's scale.
    pub checked: Checked,
    /// Where the frame buffer is and where it is mapped.
    pub physical: u64,
    pub address: u64,
    /// The table frames the mapping took, and the frames in use after.
    pub frames: u64,
    pub in_use: u64,
    /// The bytes printed before, drawn once the screen was ready, and the
    /// bytes that did not fit [`Early`].
    pub replayed: u64,
    pub lost: u64,
}

/// The name of a pixel format on the line.
fn format_name(format: PixelFormat) -> &'static str {
    match format {
        PixelFormat::RedGreenBlue => "rgb",
        PixelFormat::BlueGreenRed => "bgr",
        PixelFormat::BitMask { .. } => "mask",
    }
}

/// Writes `value` in decimal.
pub fn decimal(out: &mut dyn FnMut(&str), value: u64) {
    let mut digits = [0u8; 20];
    let mut start = digits.len();
    let mut rest = value;
    while let Some(slot) = start.checked_sub(1).and_then(|at| digits.get_mut(at)) {
        start -= 1;
        *slot = b'0' + (rest % 10) as u8;
        rest /= 10;
        if rest == 0 {
            break;
        }
    }
    out(core::str::from_utf8(digits.get(start..).unwrap_or_default()).unwrap_or("?"));
}

/// Writes `value` as `0x` and hexadecimal digits without leading zeros.
pub fn hex(out: &mut dyn FnMut(&str), value: u64) {
    let mut digits = [0u8; 16];
    let mut start = digits.len();
    let mut rest = value;
    while let Some(slot) = start.checked_sub(1).and_then(|at| digits.get_mut(at)) {
        start -= 1;
        let digit = (rest & 0xF) as u8;
        *slot = if digit < 10 {
            b'0' + digit
        } else {
            b'a' + digit - 10
        };
        rest >>= 4;
        if rest == 0 {
            break;
        }
    }
    out("0x");
    out(core::str::from_utf8(digits.get(start..).unwrap_or_default()).unwrap_or("?"));
}

/// `BISMUTH KERNEL SCREEN width=<n> height=<n> format=<rgb, bgr or mask>
/// scale=<n> cells=<columns>x<rows> fb=<address> at=<address> frames=<n>
/// in-use=<n> replayed=<bytes> lost=<bytes>`, and a newline: under 160
/// characters with QEMU's figures, so one line of cells at scale 1 holds
/// it. The pixels a line takes are on the boot stage's line.
pub fn line(report: &Report, out: &mut dyn FnMut(&str)) {
    let layout = report.checked.layout;
    let (columns, rows) = report.checked.cells();
    out("BISMUTH KERNEL SCREEN width=");
    decimal(out, u64::from(layout.width()));
    out(" height=");
    decimal(out, u64::from(layout.height()));
    out(" format=");
    out(format_name(layout.format()));
    out(" scale=");
    decimal(out, u64::from(report.checked.scale));
    out(" cells=");
    decimal(out, u64::from(columns));
    out("x");
    decimal(out, u64::from(rows));
    out(" fb=");
    hex(out, report.physical);
    out(" at=");
    hex(out, report.address);
    out(" frames=");
    decimal(out, report.frames);
    out(" in-use=");
    decimal(out, report.in_use);
    out(" replayed=");
    decimal(out, report.replayed);
    out(" lost=");
    decimal(out, report.lost);
    out("\n");
}

/// `BISMUTH KERNEL SCREEN none: the hand-off gives no display`, and a
/// newline: the boot stage found nothing to draw into.
pub fn none_line(out: &mut dyn FnMut(&str)) {
    out("BISMUTH KERNEL SCREEN none: the hand-off gives no display\n");
}

/// The start of the line printed when the kernel does not use the screen
/// it was given; the kernel carries on with the serial port only.
pub const ERROR: &str = "BISMUTH KERNEL SCREEN ERROR: ";

/// What went wrong, as the text after [`ERROR`], and a number to print
/// after it in decimal, if there is one.
pub fn reason(error: ScreenError) -> (&'static str, Option<u64>) {
    match error {
        ScreenError::Mode(error) => match error {
            DisplayError::Truncated => ("the mode information is cut short", None),
            DisplayError::NoFrameBuffer => ("the mode has no frame buffer", None),
            DisplayError::UnknownPixelFormat(format) => {
                ("the pixel format is unknown:", Some(u64::from(format)))
            }
            DisplayError::ZeroSize => ("the mode has no pixels", None),
            DisplayError::LineShorterThanWidth => ("a line is shorter than the width", None),
            DisplayError::EmptyMask => ("a colour's mask is empty", None),
            DisplayError::OverlappingMasks => ("the masks overlap", None),
            DisplayError::MaskNotContiguous => ("a mask is not one run of bits", None),
            DisplayError::PixelSizeUnclear => ("the masks do not cover 32 bits", None),
            DisplayError::Overflow => ("the frame buffer's size overflows", None),
            DisplayError::BufferTooSmall => {
                ("the frame buffer is smaller than the mode needs", None)
            }
            DisplayError::ZeroScale | DisplayError::SurfaceTooSmall => {
                ("the screen is smaller than one cell", None)
            }
        },
        ScreenError::Frames { taken, .. } => (
            "the mapping took another number of table frames than expected:",
            Some(taken),
        ),
    }
}

/// [`ERROR`], the reason and its number, and a newline.
pub fn error_line(error: ScreenError, out: &mut dyn FnMut(&str)) {
    let (text, value) = reason(error);
    out(ERROR);
    out(text);
    if let Some(value) = value {
        out(" ");
        decimal(out, value);
    }
    out("\n");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kernel_space::{DEVICE_BASE, DeviceArea, DeviceError, plan};
    use bismuth_handoff::{Kind, Region};

    const MIB: u64 = 1 << 20;
    const GIB: u64 = 1 << 30;

    /// The mode QEMU's firmware reports, as its boot line shows: 1280 by
    /// 800, blue-green-red, 1280 pixels a line, no masks.
    fn qemu_mode() -> ModeInformation {
        ModeInformation {
            version: 0,
            horizontal_resolution: 1280,
            vertical_resolution: 800,
            pixel_format: 1,
            red_mask: 0,
            green_mask: 0,
            blue_mask: 0,
            reserved_mask: 0,
            pixels_per_scan_line: 1280,
        }
    }

    fn display(mode: ModeInformation, size: u64) -> Display {
        Display {
            frame_buffer: 0x8000_0000,
            size,
            mode: mode.to_bytes(),
        }
    }

    fn text(write: impl FnOnce(&mut dyn FnMut(&str))) -> String {
        let mut out = String::new();
        write(&mut |piece| out.push_str(piece));
        out
    }

    #[test]
    fn qemus_mode_is_drawn_at_scale_one() {
        let checked = check(&display(qemu_mode(), 4_096_000)).expect("drawn into");
        assert_eq!(checked.layout.format(), PixelFormat::BlueGreenRed);
        assert_eq!(checked.layout.size(), 4_096_000);
        assert_eq!(checked.scale, 1);
        assert_eq!(checked.cells(), (160, 50));
    }

    #[test]
    fn the_scale_keeps_at_least_100_by_30_cells() {
        for (width, height, scale) in [
            (1280, 800, 1),
            (1600, 960, 2),
            (1599, 960, 1),
            (1600, 959, 1),
            (1920, 1080, 2),
            (2560, 1440, 3),
            (3840, 2160, 4),
            (640, 480, 1),
            (8, 16, 1),
            (u32::MAX, u32::MAX, 5_368_709),
        ] {
            assert_eq!(scale_for(width, height), scale, "{width} by {height}");
            let columns = width / (8 * scale);
            let rows = height / (16 * scale);
            if scale > 1 {
                assert!(columns >= LEAST_COLUMNS && rows >= LEAST_ROWS);
                let (wider, taller) = (width / (8 * (scale + 1)), height / (16 * (scale + 1)));
                assert!(wider < LEAST_COLUMNS || taller < LEAST_ROWS);
            }
        }
    }

    #[test]
    fn modes_the_library_refuses_are_refused_with_their_line() {
        let mode = qemu_mode();
        let cases = [
            (
                ModeInformation {
                    pixel_format: 3,
                    ..mode
                },
                4_096_000,
                "the mode has no frame buffer",
            ),
            (
                ModeInformation {
                    pixel_format: 9,
                    ..mode
                },
                4_096_000,
                "the pixel format is unknown: 9",
            ),
            (
                ModeInformation {
                    pixel_format: 2,
                    red_mask: 0xF800,
                    green_mask: 0x07E0,
                    blue_mask: 0x001F,
                    ..mode
                },
                4_096_000,
                "the masks do not cover 32 bits",
            ),
            (
                ModeInformation {
                    pixel_format: 2,
                    red_mask: 0xFF_0000,
                    green_mask: 0xFF_0000,
                    blue_mask: 0xFF,
                    ..mode
                },
                4_096_000,
                "the masks overlap",
            ),
            (
                ModeInformation {
                    pixels_per_scan_line: 1000,
                    ..mode
                },
                4_096_000,
                "a line is shorter than the width",
            ),
            (
                ModeInformation {
                    vertical_resolution: 0,
                    ..mode
                },
                4_096_000,
                "the mode has no pixels",
            ),
            (
                mode,
                4_095_999,
                "the frame buffer is smaller than the mode needs",
            ),
            (
                ModeInformation {
                    horizontal_resolution: 7,
                    pixels_per_scan_line: 7,
                    ..mode
                },
                4_096_000,
                "the screen is smaller than one cell",
            ),
        ];
        for (mode, size, reason) in cases {
            let error = check(&display(mode, size)).expect_err(reason);
            assert_eq!(
                text(|out| error_line(error, out)),
                format!("BISMUTH KERNEL SCREEN ERROR: {reason}\n")
            );
        }
        // A bit-mask mode whose masks cover all 32 bits is drawn into.
        let masked = ModeInformation {
            pixel_format: 2,
            red_mask: 0xFF_0000,
            green_mask: 0xFF00,
            blue_mask: 0xFF,
            reserved_mask: 0xFF00_0000,
            ..mode
        };
        assert!(check(&display(masked, 4_096_000)).is_ok());
    }

    #[test]
    fn frame_buffers_the_device_area_refuses_are_refused() {
        // QEMU's frame buffer at 2 GiB, beside memory up to 256 MiB, maps.
        let memory = [Region {
            start: 0,
            pages: 65536,
            kind: Kind::Usable,
        }];
        let area = DeviceArea::new();
        let reach = 256 * MIB;
        let planned = plan(&area, memory.into_iter(), reach, 0x8000_0000, 4_096_000);
        assert!(planned.is_ok());
        // One that overlaps memory the map covers, one that shares a 2 MiB
        // block with it, and one larger than the whole device area.
        assert_eq!(
            plan(&area, memory.into_iter(), reach, 0xF00_0000, 4_096_000),
            Err(DeviceError::Covered(0xF00_0000))
        );
        let short = [Region {
            start: 0,
            pages: 65535,
            kind: Kind::Usable,
        }];
        assert_eq!(
            plan(&area, short.into_iter(), reach, 0xFFF_F000, 4096),
            Err(DeviceError::InMap(0xFFF_F000))
        );
        assert!(matches!(
            plan(&area, memory.into_iter(), reach, 1 << 40, 1 << 40),
            Err(DeviceError::NoRoom(_))
        ));
    }

    #[test]
    fn table_frames_follow_where_the_area_stands() {
        let fb = 4_096_000;
        // The first mapping of an empty area takes a directory-pointer
        // table, a directory and a last-level table, here two of those.
        assert_eq!(table_frames(DEVICE_BASE, DEVICE_BASE, fb), 4);
        // After the local interrupt controller's page, only the second
        // 2 MiB's last-level table is new: QEMU's boot.
        assert_eq!(table_frames(DEVICE_BASE, DEVICE_BASE + 0x1000, fb), 1);
        assert_eq!(table_frames(DEVICE_BASE, DEVICE_BASE + 0x1000, 4096), 0);
        // Starting on a fresh 2 MiB after earlier mappings: its own tables.
        assert_eq!(table_frames(DEVICE_BASE, DEVICE_BASE + 2 * MIB, fb), 2);
        // Crossing into a fresh gigabyte takes a directory too.
        assert_eq!(table_frames(DEVICE_BASE, DEVICE_BASE + GIB - MIB, fb), 3);
        // Nothing for nothing; and a range of exactly one 2 MiB.
        assert_eq!(table_frames(DEVICE_BASE, DEVICE_BASE + 0x1000, 0), 0);
        assert_eq!(table_frames(DEVICE_BASE, DEVICE_BASE + 2 * MIB, 2 * MIB), 1);
        assert_eq!(
            table_frames(DEVICE_BASE, DEVICE_BASE + 2 * MIB, 2 * MIB + 1),
            2
        );
        // Across the middle of a gigabyte only last-level tables; across
        // 256 GiB, inside the area's one directory-pointer table, one
        // directory more.
        assert_eq!(table_frames(DEVICE_BASE, DEVICE_BASE + 511 * MIB, fb), 2);
        assert_eq!(
            table_frames(DEVICE_BASE, DEVICE_BASE + 256 * GIB - MIB, fb),
            3
        );
        // The first mapping of an area that starts inside a table's span
        // still takes that table: nothing was mapped before it.
        let area = DEVICE_BASE + 0x1000;
        assert_eq!(table_frames(area, area, 4096), 3);
    }

    #[test]
    fn early_text_is_kept_up_to_its_room_in_whole_characters() {
        let mut early = Early::new();
        early.push("BISMUTH KERNEL TABLES OK\n");
        assert_eq!(early.text(), "BISMUTH KERNEL TABLES OK\n");
        assert_eq!(early.counts(), (25, 0));
        let long = "x".repeat(EARLY_BYTES - 26);
        early.push(&long);
        // One byte left: a two-byte character does not fit and is lost.
        early.push("é!");
        assert_eq!(early.counts(), (EARLY_BYTES as u64 - 1, 3));
        early.push("!");
        assert_eq!(early.counts(), (EARLY_BYTES as u64, 3));
        assert!(early.text().ends_with("x!"));
        early.push("more");
        assert_eq!(early.counts(), (EARLY_BYTES as u64, 7));
        // Cut inside a character, the kept part ends at the last whole
        // one before it.
        let mut early = Early::new();
        early.push(&"x".repeat(EARLY_BYTES - 2));
        early.push("aé");
        assert!(early.text().ends_with("xa"));
        assert_eq!(early.counts(), (EARLY_BYTES as u64 - 1, 2));
        // The documented 2 KiB.
        assert_eq!(EARLY_BYTES, 2048);
    }

    #[test]
    fn the_colours_are_the_documented_ones() {
        // How the screen looks is the owner's call: a change shows here.
        assert_eq!(FOREGROUND, Colour::rgb(0xE0, 0xE0, 0xE0));
        assert_eq!(BACKGROUND, Colour::rgb(0x10, 0x18, 0x20));
    }

    #[test]
    fn cells_follow_the_scale_and_a_screen_needs_one_whole_cell() {
        let mode = |width, height| ModeInformation {
            horizontal_resolution: width,
            vertical_resolution: height,
            pixels_per_scan_line: width,
            ..qemu_mode()
        };
        let size = |width: u32, height: u32| u64::from(width) * u64::from(height) * 4;
        let checked = check(&display(mode(1920, 1080), size(1920, 1080))).unwrap();
        assert_eq!((checked.scale, checked.cells()), (2, (120, 33)));
        // One row of cells is enough; none is not, in either direction.
        let one = check(&display(mode(8, 16), size(8, 16))).unwrap();
        assert_eq!(one.cells(), (1, 1));
        for (width, height) in [(1280, 15), (7, 800)] {
            assert_eq!(
                check(&display(mode(width, height), size(width, height))),
                Err(ScreenError::Mode(DisplayError::SurfaceTooSmall)),
                "{width} by {height}"
            );
        }
    }

    #[test]
    fn the_lines_have_the_documented_shape() {
        let checked = check(&display(qemu_mode(), 4_096_000)).unwrap();
        let report = Report {
            checked,
            physical: 0x8000_0000,
            address: DEVICE_BASE + 0x1000,
            frames: 1,
            in_use: 13,
            replayed: 812,
            lost: 0,
        };
        assert_eq!(
            text(|out| line(&report, out)),
            "BISMUTH KERNEL SCREEN width=1280 height=800 format=bgr scale=1 \
             cells=160x50 fb=0x80000000 at=0xffff808000001000 frames=1 in-use=13 replayed=812 \
             lost=0\n"
        );
        assert_eq!(
            text(none_line),
            "BISMUTH KERNEL SCREEN none: the hand-off gives no display\n"
        );
        let frames = ScreenError::Frames {
            taken: 2,
            expected: 1,
        };
        assert_eq!(
            text(|out| error_line(frames, out)),
            "BISMUTH KERNEL SCREEN ERROR: the mapping took another number of table frames \
             than expected: 2\n"
        );
        assert_eq!(text(|out| hex(out, 0)), "0x0");
        assert_eq!(text(|out| hex(out, 0x9a)), "0x9a");
        assert_eq!(
            text(|out| hex(out, 0x1234_5678_90ab_cdef)),
            "0x1234567890abcdef"
        );
        assert_eq!(text(|out| hex(out, u64::MAX)), "0xffffffffffffffff");
        assert_eq!(text(|out| decimal(out, u64::MAX)), "18446744073709551615");
    }
}
