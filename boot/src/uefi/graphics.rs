//! The firmware's display: the Graphics Output Protocol's current mode, as
//! the protocol reports it. UEFI specification 2.10, section 12.9
//! ("Graphics Output Protocol"): the protocol's GUID, the protocol
//! structure and its mode structure; sections 7.3.9 and 7.3.16 for protocol lookup.
//!
//! Only read: the boot stage neither sets a mode nor draws, and what it
//! records is decided in `crate::display`.

use core::ffi::c_void;

use bismuth_handoff::MODE_INFORMATION_SIZE;

use super::{BootServices, Guid};
use crate::display::{self, Found, Reported};

/// `EFI_GRAPHICS_OUTPUT_PROTOCOL_GUID`, `{0x9042a9de, 0x23dc, 0x4a38,
/// {0x96, 0xfb, 0x7a, 0xde, 0xd0, 0x80, 0x51, 0x6a}}`, section 12.9.
const GRAPHICS_OUTPUT: Guid = Guid(
    0x9042_A9DE,
    0x23DC,
    0x4A38,
    [0x96, 0xFB, 0x7A, 0xDE, 0xD0, 0x80, 0x51, 0x6A],
);

/// `EFI_GRAPHICS_OUTPUT_PROTOCOL` (section 12.9): three functions this
/// stage does not call, kept as plain words, then the mode.
#[repr(C)]
struct GraphicsOutput {
    /// `QueryMode`, `SetMode`, `Blt`.
    _functions: [usize; 3],
    mode: *const Mode,
}

/// `EFI_GRAPHICS_OUTPUT_PROTOCOL_MODE` (section 12.9).
#[repr(C)]
struct Mode {
    max_mode: u32,
    mode: u32,
    /// `EFI_GRAPHICS_OUTPUT_MODE_INFORMATION`, `size_of_info` bytes.
    info: *const c_void,
    size_of_info: usize,
    /// `EFI_PHYSICAL_ADDRESS`.
    frame_buffer_base: u64,
    frame_buffer_size: usize,
}

// Two 32-bit fields, then a pointer at 8, a size at 16, the frame buffer's
// address at 24 and its size at 32: 40 bytes. The protocol's mode pointer
// follows its three functions, at 24.
const _: () = {
    use core::mem::{offset_of, size_of};
    assert!(offset_of!(Mode, info) == 8);
    assert!(offset_of!(Mode, size_of_info) == 16);
    assert!(offset_of!(Mode, frame_buffer_base) == 24);
    assert!(offset_of!(Mode, frame_buffer_size) == 32);
    assert!(size_of::<Mode>() == 40);
    assert!(offset_of!(GraphicsOutput, mode) == 24);
};

/// What the firmware's Graphics Output Protocol reports of its current
/// mode, read while boot services run, and what the boot stage records of
/// it (`display::record`). Prefer a GOP on ConsoleOutHandle (section 4.3).
/// When none is available there, read the first GOP LocateProtocol finds.
pub fn find(services: &BootServices) -> Found {
    // SAFETY: the GUID names the Graphics Output Protocol, whose interface
    // starts as `GraphicsOutput` (section 12.9).
    let protocol = match unsafe {
        services
            .console_out
            .and_then(|handle| {
                services
                    .protocol::<GraphicsOutput>(handle.as_ptr(), &GRAPHICS_OUTPUT)
                    .ok()
            })
            .map_or_else(|| services.locate(&GRAPHICS_OUTPUT), Ok)
    } {
        Ok(protocol) => protocol,
        Err(status) => return Found::NoProtocol(status),
    };
    // SAFETY: the firmware gave this interface for the protocol and keeps
    // it while boot services run, which they do while `services` is used;
    // its mode structure, if the pointer is not null, is the firmware's
    // too and lives as long (section 12.9). Memory is identity mapped while
    // boot services run (section 2.3.4), and the tables in use still hold
    // the firmware's mappings (`map.rs` keeps them).
    let Some(mode) = (unsafe { protocol.as_ref().mode.as_ref() }) else {
        return Found::NoMode;
    };
    let info = (!mode.info.is_null() && mode.size_of_info >= MODE_INFORMATION_SIZE).then(|| {
        // SAFETY: the firmware says `info` holds `size_of_info` bytes of
        // mode information, at least the 36 read here, in its own memory
        // that lives while boot services run (as above). Bytes, so any
        // alignment will do; copied out at once.
        unsafe { *mode.info.cast::<[u8; MODE_INFORMATION_SIZE]>() }
    });
    display::record(Reported {
        modes: mode.max_mode,
        mode: mode.mode,
        info_size: mode.size_of_info,
        info,
        frame_buffer: mode.frame_buffer_base,
        size: mode.frame_buffer_size as u64,
    })
}
