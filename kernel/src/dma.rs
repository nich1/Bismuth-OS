//! Memory the kernel lends to a device: a frame from the tracker whose
//! physical address a device is given, so that it reads and writes the
//! frame by itself, at times the kernel does not control
//! (`docs/kernel.md`, "Reaching a device", "Memory the controller
//! writes"). The NVMe controller's admin queues and its Identify buffer are
//! the first.
//!
//! Such memory is never reached through a Rust reference while the device
//! may write it: a `&[u8]` or `&mut` over it would let the compiler assume
//! nothing changes it, or that nothing reads what it writes. A
//! [`DeviceFrame`] holds the frame's token, so nothing else in the kernel
//! can lend the frame, and reaches the memory only by aligned volatile
//! 32-bit loads and stores through a raw pointer, each made exactly once
//! and in program order with the kernel's other volatile accesses, those to
//! the device's registers among them. It has no way to give the token back:
//! the frame stays in use, and the device's, for as long as the kernel
//! runs, whatever the device does. [`DeviceFrame::settled`], the one
//! reference it gives, is an `unsafe fn` whose caller promises the device
//! no longer writes the frame.

// Host tests exercise lending and settled bytes, not device word access,
// and xtask has no kernel-only nvme-stale-frames feature.
#![cfg_attr(test, allow(dead_code, unexpected_cfgs))]

use bismuth_handoff::Region;

use crate::frames::Frame;
#[cfg(test)]
use crate::kernel_physical::{Lend, Physical};
#[cfg(not(test))]
use crate::physical::{Lend, Physical};

/// The bytes of a frame.
pub const FRAME_BYTES: usize = 4096;

/// Why [`DeviceFrame::lend`] refused a frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refused {
    /// The frame may not be lent as usable memory.
    Lend(Lend),
    /// The word at this physical address did not read back as 0.
    NotZero(u64),
}

/// The pattern [`dirty`] writes, a 16-byte completion entry repeated: DW0
/// and DW1 `0xA5A5A5A5`, DW2 SQ head 1 and SQ identifier 0, DW3 command
/// identifier 0, phase tag 1, status 0: what a controller would post for
/// the first command on the admin queue, so that a completion queue left
/// with it reads as already completed, and a buffer left with it reads as
/// bytes no controller wrote.
#[cfg(feature = "nvme-stale-frames")]
pub const STALE: [u64; 2] = [0xA5A5_A5A5_A5A5_A5A5, 0x0001_0000_0000_0001];

/// With `nvme-stale-frames`, for the boot test: takes the `count` frames the
/// tracker hands out next, fills each with [`STALE`] and gives them back,
/// so that the next frames taken (the tracker gives the lowest free) are
/// those, holding what a stale completion queue would. Gives how many were
/// filled. A frame the map may not lend is given back unfilled.
///
/// # Safety
///
/// As for [`Physical::usable_words`]: `regions` the kernel's copy, the map
/// proved. The frames are the tracker's free ones, taken for their tokens
/// here and given back before anything else allocates.
#[cfg(feature = "nvme-stale-frames")]
pub unsafe fn dirty(
    physical: &Physical,
    regions: impl Iterator<Item = Region> + Clone,
    tracker: &mut crate::frames::Frames<'_>,
    count: usize,
) -> usize {
    let mut taken: [Option<Frame>; 4] = [None, None, None, None];
    let mut filled = 0;
    for slot in taken.iter_mut().take(count) {
        let Some(frame) = tracker.allocate() else {
            break;
        };
        // SAFETY: by the contract the regions are the kernel's copy and the
        // map is proved; the frame was just handed out and its token is
        // here, so nothing else uses it while the slice lives, which ends
        // with this block.
        if let Ok(words) = unsafe {
            physical.usable_words(regions.clone(), frame.address(), (FRAME_BYTES / 8) as u64)
        } {
            for (index, word) in words.iter_mut().enumerate() {
                *word = STALE[index % 2];
            }
            filled += 1;
        }
        *slot = Some(frame);
    }
    // Given back highest first, so the tracker hands them out again in the
    // same order.
    for frame in taken.iter_mut().rev().filter_map(Option::take) {
        let _ = tracker.free(frame);
    }
    filled
}

/// A frame lent to a device for good: its token, and where it appears
/// through the map of physical memory. Not `Copy` or `Clone`, since it holds
/// the token, and made only by [`DeviceFrame::lend`].
#[derive(Debug)]
pub struct DeviceFrame {
    frame: Frame,
    /// The map's address of the frame's first byte.
    at: u64,
}

impl DeviceFrame {
    /// Lends `frame` to be handed to a device: refused, the token given
    /// back with the reason, unless it is usable memory inside the map's
    /// reach, as [`Physical::usable_words`] checks; otherwise every byte is
    /// cleared, so the device finds zeros (an NVMe completion queue's phase
    /// tags must be 0 before the controller is enabled: NVM Express 1.4,
    /// 4.6, "Phase Tag"), and read back, refused unless every word reads 0;
    /// then the frame is the [`DeviceFrame`]'s for good.
    ///
    /// # Safety
    ///
    /// As for [`Physical::usable_words`]: `regions` must be the kernel's
    /// copy of the hand-off's regions and the map must have been proved, so
    /// that the frame, once found usable, is mapped writable through the
    /// map. Which frame needs no promise: `frame` is its only token, taken
    /// here, so nothing else in the kernel lends it while this lives, or
    /// after.
    pub unsafe fn lend(
        physical: &Physical,
        regions: impl Iterator<Item = Region>,
        frame: Frame,
    ) -> Result<DeviceFrame, (Frame, Refused)> {
        // SAFETY: by the contract the regions are the kernel's copy and the
        // map is proved; the frame's token is held here, so nothing else in
        // the kernel lends it or touches its memory, and no device has its
        // address yet. The slice is used only for its pointer, below, and
        // ends with this block: no reference to the frame outlives it.
        let lent =
            unsafe { physical.usable_words(regions, frame.address(), (FRAME_BYTES / 8) as u64) };
        let words = match lent {
            Ok(words) => words,
            Err(refusal) => return Err((frame, Refused::Lend(refusal))),
        };
        let start = words.as_mut_ptr();
        for index in 0..words.len() {
            // SAFETY: `index` is below the slice's length, so the word is
            // inside the frame `usable_words` lent, aligned for `u64`;
            // volatile, so that the zeros are stored before the frame's
            // address can reach a device, whatever the compiler sees of the
            // later reads.
            unsafe { start.add(index).write_volatile(0) };
        }
        // Read back: a frame that does not read as zeros is not handed to a
        // device, whose first look at it (a completion queue's phase tags)
        // depends on them. The token comes back with the word's address.
        for index in 0..words.len() {
            // SAFETY: as for the stores just above; any bits are a `u64`.
            if unsafe { start.add(index).read_volatile() } != 0 {
                let at = frame.address() + index as u64 * 8;
                return Err((frame, Refused::NotZero(at)));
            }
        }
        Ok(DeviceFrame {
            at: start as u64,
            frame,
        })
    }

    /// The frame's physical address, the one a device is given: the tracker
    /// works on the physical addresses the firmware's memory map lists, and
    /// QEMU's `q35` machine has no IOMMU, so a device's memory requests
    /// reach those addresses unchanged.
    pub fn physical(&self) -> u64 {
        self.frame.address()
    }

    /// The address of the 32-bit word `offset` bytes in, if it lies inside
    /// the frame and is aligned.
    fn word(&self, offset: usize) -> Option<u64> {
        let inside = offset.is_multiple_of(4) && offset.checked_add(4)? <= FRAME_BYTES;
        inside.then_some(self.at + offset as u64)
    }

    /// The 32-bit word `offset` bytes in, with one aligned volatile load;
    /// `None` outside the frame or unaligned. The device may have written
    /// it at any time before.
    pub fn read_u32(&self, offset: usize) -> Option<u32> {
        let at = self.word(offset)?;
        // SAFETY: `word` found the four bytes inside the frame and aligned.
        // The frame is mapped writable through the map (`lend`'s contract)
        // for as long as the kernel runs, its token is held here and nothing
        // else in the kernel reaches it; no reference to it exists but one
        // `settled` gives, whose contract keeps the device from writing it
        // meanwhile. Any bits are a `u32`. Volatile: the load is made
        // exactly once, now, and not merged with another or moved past the
        // kernel's other volatile accesses, so a word the device writes
        // between two reads is seen.
        Some(unsafe { (at as *const u32).read_volatile() })
    }

    /// Writes the 32-bit word `offset` bytes in, with one aligned volatile
    /// store; `None` outside the frame or unaligned, and nothing written.
    pub fn write_u32(&mut self, offset: usize, value: u32) -> Option<()> {
        let at = self.word(offset)?;
        // SAFETY: as for `read_u32`; `&mut self` means no reference from
        // `settled` is alive. Volatile: the store is made exactly once and
        // in program order with the kernel's other volatile accesses, so a
        // store made before a device register is written (a doorbell) comes
        // before it.
        unsafe { (at as *mut u32).write_volatile(value) };
        Some(())
    }

    /// The frame's bytes, in place.
    ///
    /// # Safety
    ///
    /// Nothing may write the frame while the reference lives: the device
    /// must have no command outstanding that names it, it must be none of
    /// the device's queues, and the device must be given its address in
    /// nothing new until the reference has ended. The kernel's own writes
    /// need `&mut self`, so the borrow keeps them out.
    pub unsafe fn settled(&self) -> &[u8; FRAME_BYTES] {
        // SAFETY: the frame is mapped through the map, 4096 bytes from `at`
        // (`lend`'s contract), any bytes are a `u8`, and by this function's
        // contract nothing writes them while the reference, tied to `&self`,
        // lives.
        unsafe { &*(self.at as *const [u8; FRAME_BYTES]) }
    }
}
