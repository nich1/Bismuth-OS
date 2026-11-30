//! What the boot stage records of the firmware's display for the kernel,
//! from what the Graphics Output Protocol reports of its current mode.
//!
//! The boot stage does not change the mode and checks nothing about its
//! layout: the kernel does that with the `display` library. It records the
//! mode's 36 bytes of information and the frame buffer's address and size
//! as the firmware gives them, or nothing when there is nothing to draw
//! into: no protocol, no mode information, a mode that has no frame buffer
//! (`PixelBltOnly`) or a frame buffer at address zero. None of those is a
//! failure; the kernel then prints on the serial port only.
//!
//! This file has no firmware code, so `xtask` also compiles it on the
//! development machine (with `#[path]`) and `cargo test --package xtask`
//! runs the tests at the bottom.

use bismuth_handoff::{Display, MODE_INFORMATION_SIZE};

/// `PixelBltOnly`, the pixel format of a mode with no frame buffer (UEFI
/// 2.10, section 12.9, `EFI_GRAPHICS_PIXEL_FORMAT`).
pub const BLT_ONLY: u32 = 3;

/// What the protocol's mode structure (`EFI_GRAPHICS_OUTPUT_PROTOCOL_MODE`)
/// says, as read: the mode number and how many there are, the mode
/// information's bytes (as many of them as the firmware says it has, up to
/// the 36 the structure carries) and its stated size, and the frame
/// buffer's address and size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reported {
    /// `MaxMode`.
    pub modes: u32,
    /// `Mode`, the current one.
    pub mode: u32,
    /// `SizeOfInfo`.
    pub info_size: usize,
    /// The first 36 bytes of `Info`, if `Info` is not null and `SizeOfInfo`
    /// is at least 36.
    pub info: Option<[u8; MODE_INFORMATION_SIZE]>,
    /// `FrameBufferBase`.
    pub frame_buffer: u64,
    /// `FrameBufferSize`.
    pub size: u64,
}

/// What the boot stage found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Found {
    /// A mode with a frame buffer, recorded for the kernel.
    Shown {
        /// What the protocol reported.
        reported: Reported,
        /// What goes in the hand-off structure.
        display: Display,
    },
    /// No protocol: `LocateProtocol` returned this status, or no status
    /// when the boot services have no such entry or gave a null interface.
    NoProtocol(Option<usize>),
    /// The protocol gave no mode structure.
    NoMode,
    /// The mode information is missing or shorter than 36 bytes: its stated
    /// size.
    NoInformation(usize),
    /// The mode has no frame buffer: its pixel format is `PixelBltOnly`, or
    /// the frame buffer's address is zero.
    NoFrameBuffer(Reported),
}

impl Found {
    /// What goes in the hand-off structure: the display, or none.
    pub fn display(&self) -> Option<Display> {
        match self {
            Found::Shown { display, .. } => Some(*display),
            _ => None,
        }
    }
}

/// The 32-bit field `index` of the mode information (UEFI 2.10, section
/// 12.9, `EFI_GRAPHICS_OUTPUT_MODE_INFORMATION`: version, width, height,
/// pixel format, the red, green, blue and reserved masks, pixels per scan
/// line), little-endian.
pub fn field(info: &[u8; MODE_INFORMATION_SIZE], index: usize) -> u32 {
    let start = index.saturating_mul(4);
    info.get(start..start.saturating_add(4))
        .and_then(|bytes| bytes.try_into().ok())
        .map(u32::from_le_bytes)
        .unwrap_or(0)
}

/// The index of `PixelFormat` among the mode information's fields.
pub const FORMAT_FIELD: usize = 3;

/// Decides what to record from what the protocol reported.
pub fn record(reported: Reported) -> Found {
    let Some(info) = reported.info else {
        return Found::NoInformation(reported.info_size);
    };
    if field(&info, FORMAT_FIELD) == BLT_ONLY || reported.frame_buffer == 0 {
        return Found::NoFrameBuffer(reported);
    }
    Found::Shown {
        reported,
        display: Display {
            frame_buffer: reported.frame_buffer,
            size: reported.size,
            mode: info,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// QEMU's mode as its standard VGA device gives it, written field by
    /// field: 1280 by 800, blue-green-red, 1280 pixels a line.
    fn info(format: u32) -> [u8; 36] {
        let mut bytes = [0; 36];
        for (i, value) in [0, 1280, 800, format, 0, 0, 0, 0, 1280]
            .into_iter()
            .enumerate()
        {
            bytes[4 * i..4 * i + 4].copy_from_slice(&u32::to_le_bytes(value));
        }
        bytes
    }

    fn reported(info: Option<[u8; 36]>, frame_buffer: u64) -> Reported {
        Reported {
            modes: 30,
            mode: 0,
            info_size: 36,
            info,
            frame_buffer,
            size: 0x40_0000,
        }
    }

    #[test]
    fn a_mode_with_a_frame_buffer_is_recorded_as_given() {
        for format in [0, 1, 2, 7] {
            let reported = reported(Some(info(format)), 0x8000_0000);
            let found = record(reported);
            let display = Display {
                frame_buffer: 0x8000_0000,
                size: 0x40_0000,
                mode: info(format),
            };
            assert_eq!(found, Found::Shown { reported, display });
            assert_eq!(found.display(), Some(display));
        }
    }

    #[test]
    fn nothing_to_draw_into_records_none() {
        let blt = reported(Some(info(BLT_ONLY)), 0x8000_0000);
        assert_eq!(record(blt), Found::NoFrameBuffer(blt));
        let zero = reported(Some(info(1)), 0);
        assert_eq!(record(zero), Found::NoFrameBuffer(zero));
        let missing = Reported {
            info_size: 20,
            ..reported(None, 0x8000_0000)
        };
        assert_eq!(record(missing), Found::NoInformation(20));
        for found in [
            record(blt),
            record(zero),
            record(missing),
            Found::NoMode,
            Found::NoProtocol(Some(14)),
        ] {
            assert_eq!(found.display(), None);
        }
    }

    #[test]
    fn fields_are_read_little_endian_at_their_offsets() {
        let info = info(1);
        let fields: Vec<u32> = (0..9).map(|i| field(&info, i)).collect();
        assert_eq!(fields, [0, 1280, 800, 1, 0, 0, 0, 0, 1280]);
        assert_eq!(field(&info, 9), 0);
    }
}
