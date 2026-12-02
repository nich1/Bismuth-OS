//! The only place a physical address becomes one the kernel can use: the
//! boot stage maps all physical memory at a fixed place in the kernel's
//! half (`docs/boot.md`, "The map of physical memory"), and the hand-off
//! structure says where it starts and how far it reaches. An address is the
//! map's base plus the physical address, if it lies inside the reach;
//! outside it is refused with an error, never a panic.
//!
//! Inside the reach, a 2 MiB block that holds no memory the map covers
//! ([`bismuth_handoff::Kind::in_physical_map`]) is not mapped, so touching
//! it faults: [`Physical::address`] does not know which blocks those are,
//! only the hand-off's regions do. A block that does hold covered memory
//! is mapped whole, writable, even where part of it is left out: with
//! 256 MiB, QEMU's 512 KiB of reserved memory at 0xF6ED000 shares a block
//! with usable memory, and block 0 holds the unlisted hole below 1 MiB.
//! Such bytes, like firmware runtime and ACPI preserved memory, which are
//! covered, must never be touched through the map.
//!
//! The address arithmetic has no hardware code, so `xtask` also compiles
//! this file on the development machine (with `#[path]`) and runs the tests
//! at the bottom. The `unsafe` functions read and write through the map.
//! The one that lends words to be written, [`Physical::usable_words`],
//! lends only memory the hand-off lists as usable, held to the regions by
//! [`not_usable`] first, which is tested here too.

// Host tests cover arithmetic and the DMA lender on owned backing memory.
// `xtask` tests the guards with injected reads; raw reads run in the kernel.
#![cfg_attr(test, allow(dead_code))]

use bismuth_handoff::{Kind, PhysicalMap, Region};
use bismuth_paging::PhysicalMemory;

use crate::frames::{Frames, TableFrames};

/// A physical address the map does not reach, or a refused table page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Outside {
    /// The address asked for.
    pub physical: u64,
}

/// The map of physical memory, as the hand-off structure describes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Physical {
    map: PhysicalMap,
}

impl Physical {
    /// The map `map` describes, or `None` unless its fields keep the rules
    /// of [`PhysicalMap::is_valid`], the ones the hand-off reader holds
    /// them to: [`Physical::address`]'s sum relies on them.
    pub fn new(map: PhysicalMap) -> Option<Self> {
        map.is_valid().then_some(Physical { map })
    }

    /// Where physical address 0 appears.
    pub fn base(&self) -> u64 {
        self.map.base
    }

    /// How many bytes of physical addresses, from 0, the map covers.
    pub fn reach(&self) -> u64 {
        self.map.reach
    }

    /// The address at which the `length` bytes from physical address
    /// `physical` can be used, or [`Outside`] unless all of them lie inside
    /// the reach. A length of zero is refused.
    pub fn address(&self, physical: u64, length: u64) -> Result<u64, Outside> {
        let outside = Outside { physical };
        let end = physical.checked_add(length).ok_or(outside)?;
        if length == 0 || end > self.map.reach {
            return Err(outside);
        }
        // `base + reach` fits in 64 bits (`PhysicalMap::is_valid`), and
        // `physical < reach`.
        Ok(self.map.base + physical)
    }

    /// Entry `index` of an aligned table page wholly inside the reach and
    /// a Usable, Kernel, BootServices or Loader region; otherwise `Outside`.
    ///
    /// # Safety
    ///
    /// `regions` must be the hand-off's regions or the kernel's copy.
    /// The accepted page must really contain a table, mapped readable at
    /// this map's base. Nothing writes it but the processor's accessed and
    /// dirty bits. Region eligibility does not prove that bootstrap mapping.
    pub unsafe fn read_entry(
        &self,
        regions: impl Iterator<Item = Region>,
        physical: u64,
        index: u64,
    ) -> Result<u64, Outside> {
        self.read_entry_with(regions, physical, index, |address| {
            // SAFETY: the caller promises a readable table through this
            // map; the shared guard checked the whole page and the index.
            unsafe { (address as *const u64).read_volatile() }
        })
    }

    fn table_address(
        &self,
        mut regions: impl Iterator<Item = Region>,
        physical: u64,
    ) -> Result<u64, Outside> {
        if !physical.is_multiple_of(4096) {
            return Err(Outside { physical });
        }
        let address = self.address(physical, 4096)?;
        let end = physical + 4096; // `address` checked this sum.
        if !regions.any(|region| {
            matches!(
                region.kind,
                Kind::Usable | Kind::Kernel | Kind::BootServices | Kind::Loader
            ) && region.start <= physical
                && end <= region.end()
        }) {
            return Err(Outside { physical });
        }
        Ok(address)
    }

    // Both production consumers use these adapters. Tests substitute only
    // the last, raw read, so removing a guard is safe and observable there.
    fn read_entry_with(
        &self,
        regions: impl Iterator<Item = Region>,
        physical: u64,
        index: u64,
        mut read: impl FnMut(u64) -> u64,
    ) -> Result<u64, Outside> {
        if index >= 512 {
            return Err(Outside { physical });
        }
        let address = self.table_address(regions, physical)?;
        Ok(read(address + index * 8))
    }

    fn read_table_with(
        &self,
        regions: impl Iterator<Item = Region>,
        physical: u64,
        table: &mut [u64; 512],
        mut read: impl FnMut(u64) -> u64,
    ) -> Result<(), Outside> {
        let address = self.table_address(regions, physical)?;
        for (index, entry) in (0u64..).zip(table.iter_mut()) {
            *entry = read(address + index * 8);
        }
        Ok(())
    }

    /// The eight bytes at `physical`, read through the map.
    ///
    /// # Safety
    ///
    /// `physical` must be 8-byte aligned in memory the map covers (a region
    /// of a kind [`bismuth_handoff::Kind::in_physical_map`] accepts), not
    /// written by anything else meanwhile.
    pub unsafe fn read_u64(&self, physical: u64) -> Result<u64, Outside> {
        let address = self.address(physical, 8)?;
        // SAFETY: by the contract the address is aligned and mapped,
        // readable, through the map, inside the reach just checked.
        Ok(unsafe { (address as *const u64).read_volatile() })
    }

    /// The `length` bytes from physical address `physical`, in place
    /// through the map, borrowed for as long as `self` is: how the kernel
    /// reads a table of any length without copying it, since it has no
    /// heap and its stack is 64 KiB. [`Outside`] unless all of them lie
    /// inside the reach, and for a length of zero, as
    /// [`Physical::address`] gives it; nothing is read before that check.
    ///
    /// # Safety
    ///
    /// Every byte must lie in a 2 MiB block the map maps (one that holds
    /// memory of a kind [`bismuth_handoff::Kind::in_physical_map`]
    /// accepts), and nothing may write them while the slice lives. Memory
    /// the hand-off lists wholly as ACPI reclaimable or ACPI preserved
    /// meets both today: those kinds are covered, so every block that
    /// holds them is mapped, and nothing in the kernel writes them. The
    /// firmware does write some ACPI preserved memory while the system
    /// runs; a caller must lend only bytes it does not write, which holds
    /// for every ACPI table but the FACS, and the kernel does not read
    /// that one.
    pub unsafe fn bytes(&self, physical: u64, length: u64) -> Result<&[u8], Outside> {
        let address = self.address(physical, length)?;
        let length = usize::try_from(length).map_err(|_| Outside { physical })?;
        // SAFETY: `address` is the map's address of the range, which lies
        // inside the reach (just checked) and so inside the map, whose end
        // fits in 64 bits: it is not null, and `length` is at most the
        // reach, far below `isize::MAX`. By the contract every byte is
        // mapped, readable, and unchanged for as long as the slice lives;
        // bytes need no alignment.
        Ok(unsafe { core::slice::from_raw_parts(address as *const u8, length) })
    }

    /// Writes `value` to the eight bytes at `physical` through the map.
    ///
    /// # Safety
    ///
    /// As for [`Physical::read_u64`], and the bytes must be the caller's to
    /// change: free memory nothing else uses, or memory it owns.
    pub unsafe fn write_u64(&self, physical: u64, value: u64) -> Result<(), Outside> {
        let address = self.address(physical, 8)?;
        // SAFETY: by the contract the address is aligned, mapped writable
        // through the map, and the caller's to write.
        unsafe { (address as *mut u64).write_volatile(value) }
        Ok(())
    }

    /// The `words` eight-byte words from physical address `physical`, in
    /// place through the map, lent to be written for the lifetime the
    /// caller chooses: how the kernel keeps the frame tracker's bitmap and
    /// writes a frame it allocated, with no heap. Refused with [`Lend`],
    /// before anything is touched, unless `physical` starts a page and every
    /// byte lies inside the reach and in regions `regions` lists as usable
    /// (see [`not_usable`]).
    ///
    /// # Safety
    ///
    /// `regions` must be the hand-off's regions, or the kernel's copy of
    /// them, and the map must have been proved (`prove_map`), so that every
    /// 2 MiB block holding usable memory is mapped writable. For as long as
    /// the slice lives the words must be the caller's alone: memory the
    /// frame tracker has not handed to anyone else, or has handed to the
    /// caller, which nothing else in the kernel reads or writes and no
    /// other slice from this function covers.
    pub unsafe fn usable_words<'m>(
        &self,
        regions: impl Iterator<Item = Region>,
        physical: u64,
        words: u64,
    ) -> Result<&'m mut [u64], Lend> {
        if !physical.is_multiple_of(4096) {
            return Err(Lend::Unaligned(physical));
        }
        let length = words.checked_mul(8).ok_or(Lend::Outside(physical))?;
        let address = self
            .address(physical, length)
            .map_err(|outside| Lend::Outside(outside.physical))?;
        if let Some(at) = not_usable(regions, physical, physical + length) {
            return Err(Lend::NotUsable(at));
        }
        let words = usize::try_from(words).map_err(|_| Lend::Outside(physical))?;
        // SAFETY: `address` is the map's address of the range, inside the
        // reach (just checked) and so inside the map, whose end fits in 64
        // bits: not null, aligned for `u64` (a page), and at most the reach
        // long, far below `isize::MAX`. Every byte is usable memory (just
        // checked), so by the contract it is mapped writable through the
        // proved map, and the caller's alone while the slice lives. Usable
        // memory was given up by the firmware and holds no Rust value, and
        // any bits are a valid `u64`.
        Ok(unsafe { core::slice::from_raw_parts_mut(address as *mut u64, words) })
    }
}

/// Why [`Physical::usable_words`] refused to lend memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lend {
    /// The address does not start a page.
    Unaligned(u64),
    /// The range is empty, or reaches past the map's reach, from this
    /// address.
    Outside(u64),
    /// The byte at this address is not in a region listed as usable.
    NotUsable(u64),
}

/// The first byte from `start` up to `end` that is not in a region
/// `regions` lists as usable, or `None` if all are: a range may span
/// neighbouring usable regions, but a gap between regions, or a region of
/// any other kind, stops it. The regions are sorted and do not overlap, as
/// the hand-off's reader guarantees.
pub fn not_usable(regions: impl Iterator<Item = Region>, start: u64, end: u64) -> Option<u64> {
    // The first byte not yet found in usable memory.
    let mut next = start;
    for region in regions {
        if next >= end {
            break;
        }
        if region.end() <= next {
            continue;
        }
        if region.start > next || region.kind != Kind::Usable {
            return Some(next);
        }
        next = region.end();
    }
    (next < end).then_some(next)
}

/// The address tables in use, read through the map for
/// `bismuth_paging::translate`, which only reads. Each table asked for is
/// copied out; a page outside the reach or eligible regions reads as
/// empty and is remembered.
pub struct Tables<'a, R, F = fn(u64) -> u64> {
    physical: &'a Physical,
    regions: R,
    read: F,
    copy: [u64; 512],
    /// The first table refused by the reach, alignment or region guard.
    pub outside: Option<Outside>,
}

impl<'a, R: Iterator<Item = Region> + Clone> Tables<'a, R> {
    /// A reader of the tables under the top-level table in CR3.
    ///
    /// # Safety
    ///
    /// Only for `bismuth_paging::translate` from the top-level table in
    /// CR3, which asks only for that table and the tables its entries lead
    /// to. The regions must be genuine and each accepted table mapped
    /// readable, as [`Physical::read_entry`] requires.
    pub unsafe fn new(physical: &'a Physical, regions: R) -> Self {
        Tables {
            physical,
            regions,
            read: |address: u64| {
                // SAFETY: the constructor promises readable tables; the
                // shared guard checks eligibility before this callback.
                unsafe { (address as *const u64).read_volatile() }
            },
            copy: [0; 512],
            outside: None,
        }
    }
}

impl<R: Iterator<Item = Region> + Clone, F: FnMut(u64) -> u64> PhysicalMemory for Tables<'_, R, F> {
    /// None: reading the tables never needs a frame.
    fn allocate_frame(&mut self) -> Option<u64> {
        None
    }

    fn table(&mut self, address: u64) -> &mut [u64; 512] {
        if let Err(outside) = self.physical.read_table_with(
            self.regions.clone(),
            address,
            &mut self.copy,
            &mut self.read,
        ) {
            self.copy = [0; 512];
            self.outside.get_or_insert(outside);
        }
        &mut self.copy
    }
}

/// The kernel's own address tables, for `bismuth_paging`'s mapping: frames
/// from the frame tracker, whose tokens go straight into the record of the
/// kernel's table frames (`frames::TableFrames`) and stay there for good,
/// and each table lent through the map, as words of usable memory
/// ([`Physical::usable_words`]), one at a time, and only if the record
/// holds its frame. A table that may not be lent reads as an empty scratch
/// table whose writes go nowhere, and is remembered in `refused`; a frame
/// the record had no room for is given back to the tracker and remembered
/// in `full`; the caller checks both after mapping.
pub struct OwnTables<'a, 't, R> {
    physical: &'a Physical,
    frames: &'a mut Frames<'t>,
    kept: &'a mut TableFrames,
    regions: R,
    scratch: [u64; 512],
    /// The frames taken from the tracker.
    pub taken: u64,
    /// The first table asked for that could not be lent.
    pub refused: Option<u64>,
    /// Whether a frame was taken that the record had no room for.
    pub full: bool,
}

impl<'a, 't, R: Iterator<Item = Region> + Clone> OwnTables<'a, 't, R> {
    /// Tables whose frames come from `frames`, are kept in `kept` and are
    /// lent through the map.
    ///
    /// # Safety
    ///
    /// `regions` must be the kernel's copy of the hand-off's regions and
    /// the map must have been proved (`prove_map`), as
    /// [`Physical::usable_words`] requires. Which frames are lent needs no
    /// promise: only those whose tokens `kept` holds, which it took from
    /// the tracker and keeps for good, and which nothing but an `OwnTables`
    /// lends, one at a time while `kept` is borrowed. The processor reads
    /// the tables in use, and may set accessed and dirty bits in their
    /// present entries meanwhile; the library reads entries and writes only
    /// entries that are not present, which the processor never writes.
    pub unsafe fn new(
        physical: &'a Physical,
        frames: &'a mut Frames<'t>,
        kept: &'a mut TableFrames,
        regions: R,
    ) -> Self {
        OwnTables {
            physical,
            frames,
            kept,
            regions,
            scratch: [0; 512],
            taken: 0,
            refused: None,
            full: false,
        }
    }
}

impl<R: Iterator<Item = Region> + Clone> PhysicalMemory for OwnTables<'_, '_, R> {
    /// The lowest free frame the tracker has, now in use, its token kept
    /// for good among the kernel's table frames; or, if that record has no
    /// room, none, the frame given back. Its contents are left as they
    /// are: the library zeroes every frame it takes.
    fn allocate_frame(&mut self) -> Option<u64> {
        let frame = self.frames.allocate()?;
        match self.kept.keep(frame) {
            Ok(address) => {
                self.taken += 1;
                Some(address)
            }
            Err(frame) => {
                self.full = true;
                // Its token is this tracker's and the frame in use, so the
                // library takes it back.
                let _ = self.frames.free(frame);
                None
            }
        }
    }

    fn table(&mut self, address: u64) -> &mut [u64; 512] {
        if self.kept.holds(address) {
            // SAFETY: by `OwnTables::new`'s contract the regions are the
            // kernel's copy and the map is proved. `kept` holds `address`:
            // a frame the tracker handed out whose token it took and keeps
            // for good, so nothing else has the token to lend it by, and
            // nothing but an `OwnTables` holding `kept` borrowed lends it,
            // here, while `self` is borrowed: one slice at a time, touched
            // otherwise only by the processor. `usable_words` refuses it
            // unless it is usable memory inside the reach.
            let lent = unsafe {
                self.physical
                    .usable_words(self.regions.clone(), address, 512)
            };
            if let Ok(Ok(table)) = lent.map(<&mut [u64; 512]>::try_from) {
                return table;
            }
        }
        self.refused.get_or_insert(address);
        self.scratch = [0; 512];
        &mut self.scratch
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: u64 = 0xFFFF_8000_0000_0000;

    fn map(reach: u64) -> Physical {
        Physical::new(PhysicalMap { base: BASE, reach }).expect("a valid map")
    }

    #[test]
    fn device_frame_lend_clears_every_byte_of_a_dirty_frame() {
        use crate::kernel_dma::DeviceFrame;

        // A stable, page-aligned allocation replaces one physical frame.
        // Every byte starts nonzero, including the tail beyond the first
        // completion entry a device might overwrite.
        #[repr(align(4096))]
        struct Backing([u8; 4096]);
        let mut backing = Box::new(Backing([0xA5; 4096]));
        let host = backing.0.as_mut_ptr() as u64;
        let address = 0x10_0000u64;
        let base = host.checked_sub(address).unwrap();
        let reach = address.checked_add(4096).unwrap();
        assert_eq!(base.checked_add(reach), host.checked_add(4096));
        // Only this test bypasses the hardware map's high-half rules.
        // The sole usable region maps exactly to the owned allocation.
        let physical = Physical {
            map: PhysicalMap { base, reach },
        };
        let regions = [region(address, 1, Kind::Usable)];
        let mut bitmap = [0u64; 2];
        let mut tracker = bismuth_frames::Tracker::new(&mut bitmap, address, 1).unwrap();
        tracker.add_usable(address, 1).unwrap();
        let mut frames = Frames::wrap(tracker);
        let frame = frames.allocate().unwrap();
        assert_eq!(frame.address(), address);
        assert!(frames.allocate().is_none());
        {
            // SAFETY: owned, aligned backing replaces the proved hardware
            // map: base + address names its 4096 writable bytes, and the
            // only usable region describes exactly those bytes. The real
            // tracker handed out this frame's sole token. No backing
            // reference is used while lent, no device has the address and
            // no other reader or writer exists. The allocation stays alive
            // until both the DeviceFrame and its settled view are gone.
            let lent = unsafe { DeviceFrame::lend(&physical, regions.into_iter(), frame) }
                .expect("the real lender accepts the owned frame");
            assert_eq!(lent.physical(), address);
            // SAFETY: no device exists and nothing writes the backing;
            // the view ends before the lender and allocation are dropped.
            let bytes = unsafe { lent.settled() };
            assert_eq!(bytes.len(), 4096);
            for (offset, byte) in bytes.iter().enumerate() {
                assert_eq!(*byte, 0, "uncleared byte at offset {offset}");
            }
        }
        // Keep the allocation alive through the entire lending scope.
        drop(backing);
    }

    #[test]
    fn a_map_the_hand_off_reader_would_refuse_is_refused() {
        for (base, reach) in [
            // Its end does not fit in 64 bits: `address(0x1000, 8)` would
            // overflow.
            (0xFFFF_FFFF_FFFF_F000, 2 << 20),
            (0xFFFF_FFFF_FFE0_0000, 2 << 20),
            (0xFFFF_FFFF_FFC0_0000, 4 << 20),
            // In the lower half, off 2 MiB, no reach, a reach off 2 MiB.
            (0x0000_7FFF_FFE0_0000, 2 << 20),
            (BASE + 0x1000, 2 << 20),
            (BASE, 0),
            (BASE, (2 << 20) + 0x1000),
        ] {
            assert_eq!(
                Physical::new(PhysicalMap { base, reach }),
                None,
                "{base:#x} {reach:#x}"
            );
        }
        // Ending 2 MiB below the end of the address range is still a valid
        // map.
        let last = Physical::new(PhysicalMap {
            base: 0xFFFF_FFFF_FFC0_0000,
            reach: 2 << 20,
        })
        .expect("a valid map");
        assert_eq!(last.address(0x1000, 8), Ok(0xFFFF_FFFF_FFC0_1000));
    }

    #[test]
    fn an_address_inside_the_reach_is_the_base_plus_it() {
        let physical = map(256 << 20);
        assert_eq!(physical.address(0, 1), Ok(BASE));
        assert_eq!(physical.address(0x0234_5678, 8), Ok(BASE + 0x0234_5678));
        // Ending exactly at the reach.
        assert_eq!(
            physical.address((256 << 20) - 8, 8),
            Ok(BASE + (256 << 20) - 8)
        );
        assert_eq!((physical.base(), physical.reach()), (BASE, 256 << 20));
    }

    #[test]
    fn an_address_outside_the_reach_is_refused() {
        let physical = map(256 << 20);
        for (at, length) in [
            (256 << 20, 1),
            ((256 << 20) - 4, 8),
            (u64::MAX, 1),
            (u64::MAX - 7, 16),
            (0x1000, 0),
        ] {
            assert_eq!(
                physical.address(at, length),
                Err(Outside { physical: at }),
                "{at:#x} {length}"
            );
        }
    }

    #[test]
    fn bytes_outside_the_reach_are_refused_before_anything_is_read() {
        // The map's addresses do not exist on the development machine, so
        // only refusals can be shown here: each returns before the slice is
        // made. The boot test reads tables through it.
        let physical = map(256 << 20);
        for (at, length) in [
            (256 << 20, 1),
            ((256 << 20) - 35, 36),
            (0x8000_0000, 36),
            (u64::MAX - 7, 16),
            (0x0F77_E014, 0),
        ] {
            // SAFETY: every case is outside the reach or empty, so `bytes`
            // refuses it without making a slice.
            let read = unsafe { physical.bytes(at, length) };
            assert_eq!(read, Err(Outside { physical: at }), "{at:#x} {length}");
        }
    }

    #[test]
    fn table_guard_checks_kinds_boundaries_and_never_reads_refusals() {
        let physical = map(4 << 20);
        let mut reads = 0;
        assert_eq!(
            physical.read_entry_with(
                [region(0x1000, 3, Kind::Kernel)].into_iter(),
                0x1008,
                0,
                |_| {
                    reads += 1;
                    0
                }
            ),
            Err(Outside { physical: 0x1008 })
        );
        assert_eq!(reads, 0);
        for kind in [
            Kind::Usable,
            Kind::Kernel,
            Kind::BootServices,
            Kind::Loader,
            Kind::FirmwareRuntime,
            Kind::AcpiReclaimable,
            Kind::AcpiPreserved,
            Kind::Device,
            Kind::Persistent,
            Kind::Reserved,
            Kind::from_number(99),
        ] {
            let allowed = matches!(
                kind,
                Kind::Usable | Kind::Kernel | Kind::BootServices | Kind::Loader
            );
            let regions = [region(0x1000, 1, kind), region((4 << 20) - 4096, 1, kind)];
            for (at, index, valid) in [
                (0x1000, 0, true),
                (0x1000, 511, true),
                ((4 << 20) - 4096, 511, true),
                (0, 0, false),
                (0x2000, 0, false),
                (2 << 20, 0, false),
                (4 << 20, 0, false),
                (u64::MAX - 4095, 0, false),
                (0x1001, 0, false),
                (0x1000, 512, false),
                (0x1000, u64::MAX, false),
            ] {
                let mut reads = Vec::new();
                let result = physical.read_entry_with(regions.into_iter(), at, index, |address| {
                    reads.push(address);
                    42
                });
                if allowed && valid {
                    assert_eq!(result, Ok(42));
                    assert_eq!(reads, [BASE + at + index * 8]);
                } else {
                    assert_eq!(
                        result,
                        Err(Outside { physical: at }),
                        "{kind:?} {at:#x} {index}"
                    );
                    assert!(reads.is_empty());
                }
            }
            let mut copy = [77; 512];
            let mut reads = 0;
            let result =
                physical.read_table_with(regions.into_iter(), 0x1000, &mut copy, |address| {
                    reads += 1;
                    address
                });
            assert_eq!(result.is_ok(), allowed);
            assert_eq!(reads, if allowed { 512 } else { 0 });
            assert_eq!(
                copy,
                if allowed {
                    core::array::from_fn(|index| BASE + 0x1000 + index as u64 * 8)
                } else {
                    [77; 512]
                }
            );
        }
    }

    #[test]
    fn paging_reader_guards_roots_and_children_and_resets_scratch() {
        let physical = map(2 << 20);
        for accepted in 0..=4u64 {
            let regions = [region(0x1000, accepted, Kind::Kernel)];
            let mut reads = Vec::new();
            let mut tables = Tables {
                physical: &physical,
                regions: regions.into_iter(),
                copy: [99; 512],
                outside: None,
                read: |address: u64| {
                    reads.push(address);
                    let offset = address - BASE;
                    if offset.is_multiple_of(4096) {
                        if offset == 0x4000 {
                            0x9003
                        } else {
                            offset + 4096 + 3
                        }
                    } else {
                        0
                    }
                },
            };
            let found = bismuth_paging::translate(&mut tables, 0x1000, 0);
            if accepted == 4 {
                assert_eq!(found.map(|(at, _)| at), Some(0x9000));
                assert_eq!(tables.outside, None);
            } else {
                assert_eq!(found, None);
                assert_eq!(
                    tables.outside,
                    Some(Outside {
                        physical: (accepted + 1) * 4096
                    })
                );
                assert_eq!(tables.copy, [0; 512]);
            }
            // A later refusal must clear even a previous successful copy,
            // and must not replace the first refusal.
            tables.table(0x7000);
            assert_eq!(tables.copy, [0; 512]);
            let first = tables.outside;
            tables.table(0x8000);
            assert_eq!(tables.outside, first);
            assert_eq!(tables.allocate_frame(), None);
            assert_eq!(reads.len(), accepted as usize * 512);
            assert!(reads.iter().all(|at| *at < BASE + (accepted + 1) * 4096));
        }
    }

    #[test]
    fn proof_entry_adapter_guards_roots_and_descendants() {
        use crate::kernel_proof::{ProofError, check_map};
        use bismuth_handoff::Handoff;
        let physical = map(2 << 20);
        for accepted in 0..=3u64 {
            // A genuine decoded hand-off: only the initial pages are table
            // storage; a later ACPI region establishes the map's reach.
            let regions = [(0x1000u64, accepted, 2u32), (0x10_0000, 1, 6)];
            let regions: Vec<_> = regions.into_iter().filter(|r| r.1 != 0).collect();
            let mut bytes = b"BISMHAND".to_vec();
            bytes.extend(1u16.to_le_bytes());
            bytes.extend(1u16.to_le_bytes());
            bytes.extend((40 + 24 * regions.len() as u32).to_le_bytes());
            bytes.extend(40u32.to_le_bytes());
            bytes.extend((regions.len() as u32).to_le_bytes());
            bytes.extend(BASE.to_le_bytes());
            bytes.extend((2u64 << 20).to_le_bytes());
            for (start, pages, kind) in regions {
                bytes.extend(start.to_le_bytes());
                bytes.extend(pages.to_le_bytes());
                bytes.extend(kind.to_le_bytes());
                bytes.extend([0; 4]);
            }
            let handoff = Handoff::read(&bytes).unwrap();
            let mut reads = Vec::new();
            let result = check_map(&handoff, BASE, physical.reach(), 0x1000, |table, index| {
                physical
                    .read_entry_with(handoff.regions(), table, index, |address| {
                        reads.push(address);
                        match address - BASE {
                            0x1800 => 0x2003,
                            0x2000 => 0x3003,
                            0x3000 => (1 << 63) | 0x83,
                            _ => 0,
                        }
                    })
                    .ok()
            });
            if accepted == 3 {
                assert_eq!(result, Ok((2, 1)));
                assert_eq!(reads.len(), 1025);
            } else {
                assert_eq!(result, Err(ProofError::OutsideMap((accepted + 1) * 4096)));
                assert_eq!(reads.len(), accepted as usize);
                assert!(reads.iter().all(|at| *at < BASE + (accepted + 1) * 4096));
            }
        }
    }

    fn region(start: u64, pages: u64, kind: Kind) -> Region {
        Region { start, pages, kind }
    }

    /// Usable memory from 1 MiB for 16 pages, touching usable memory for
    /// 16 more, boot-services memory, a gap, then usable memory again.
    fn listed() -> [Region; 4] {
        [
            region(0x10_0000, 16, Kind::Usable),
            region(0x11_0000, 16, Kind::Usable),
            region(0x12_0000, 16, Kind::BootServices),
            region(0x14_0000, 16, Kind::Usable),
        ]
    }

    #[test]
    fn a_range_must_lie_wholly_in_usable_regions() {
        let regions = listed();
        let check = |start, end| not_usable(regions.iter().copied(), start, end);
        // Inside one region, ending at its end, across two touching ones.
        assert_eq!(check(0x10_0000, 0x10_1000), None);
        assert_eq!(check(0x10_8000, 0x11_0000), None);
        assert_eq!(check(0x10_f000, 0x11_1000), None);
        assert_eq!(check(0x10_0000, 0x12_0000), None);
        assert_eq!(check(0x14_0000, 0x15_0000), None);
        // Into boot-services memory, across it, into the gap, past the
        // last region, before the first.
        assert_eq!(check(0x11_f000, 0x12_0008), Some(0x12_0000));
        assert_eq!(check(0x12_0000, 0x12_1000), Some(0x12_0000));
        assert_eq!(check(0x11_0000, 0x14_1000), Some(0x12_0000));
        assert_eq!(check(0x13_0000, 0x13_1000), Some(0x13_0000));
        assert_eq!(check(0x14_f000, 0x15_0001), Some(0x15_0000));
        assert_eq!(check(0x0F_F000, 0x10_1000), Some(0x0F_F000));
        // No regions at all.
        assert_eq!(not_usable([].into_iter(), 0x1000, 0x2000), Some(0x1000));
        // Every other kind is refused.
        for kind in [
            Kind::Kernel,
            Kind::Loader,
            Kind::FirmwareRuntime,
            Kind::AcpiReclaimable,
            Kind::AcpiPreserved,
            Kind::Device,
            Kind::Persistent,
            Kind::Reserved,
        ] {
            let regions = [region(0x10_0000, 1, kind)];
            assert_eq!(
                not_usable(regions.into_iter(), 0x10_0000, 0x10_0008),
                Some(0x10_0000),
                "{kind:?}"
            );
        }
    }

    #[test]
    fn own_tables_lend_only_the_table_frames_they_keep() {
        // Only refusals can be shown on the development machine, as for
        // `bytes`: each returns the scratch table before a slice is made.
        // The tracker's frames lie at the reach, so even the ones kept are
        // refused by `usable_words` before a slice is made.
        let physical = map(2 << 20);
        let regions = [
            region(0x10_0000, 16, Kind::Usable),
            region(0x12_0000, 16, Kind::BootServices),
            region(0x20_0000, 32, Kind::Usable),
        ];
        let mut bitmap = [0u64; 2];
        let mut tracker = bismuth_frames::Tracker::new(&mut bitmap, 0x20_0000, 32).unwrap();
        tracker.add_usable(0x20_0000, 32).unwrap();
        let mut frames = Frames::wrap(tracker);
        let mut kept = TableFrames::new();
        // SAFETY: only refusals are asked for: frames past the reach,
        // usable memory not kept, boot-services memory and a gap.
        let mut tables =
            unsafe { OwnTables::new(&physical, &mut frames, &mut kept, regions.iter().copied()) };
        assert_eq!(tables.allocate_frame(), Some(0x20_0000));
        assert_eq!(tables.allocate_frame(), Some(0x20_1000));
        assert_eq!(tables.taken, 2);
        assert!(!tables.full);
        for (at, first) in [
            (0x20_1000, 0x20_1000),
            (0x10_0000, 0x20_1000),
            (0x10_1000, 0x20_1000),
            (0x12_0000, 0x20_1000),
            (0x13_0000, 0x20_1000),
        ] {
            let table = tables.table(at);
            assert_eq!(*table, [0; 512], "{at:#x}");
            // Writes go to the scratch table, which reads empty next time.
            table[3] = 7;
            assert_eq!(tables.refused, Some(first), "{at:#x}");
        }
        assert_eq!(*tables.table(0x12_0000), [0; 512]);
        // A usable frame inside the reach that was never kept is refused
        // first, before `usable_words` is asked.
        let mut fresh = TableFrames::new();
        // SAFETY: as above.
        let mut other =
            unsafe { OwnTables::new(&physical, &mut frames, &mut fresh, regions.iter().copied()) };
        let _ = other.table(0x10_0000);
        assert_eq!(other.refused, Some(0x10_0000));
        assert_eq!(frames.counts().in_use, 2);
        assert!(kept.holds(0x20_0000) && kept.holds(0x20_1000));
        assert!(!kept.holds(0x10_0000));
    }

    #[test]
    fn own_tables_give_a_frame_back_when_the_record_is_full() {
        let physical = map(2 << 20);
        let regions = [region(0x20_0000, 64, Kind::Usable)];
        let mut bitmap = [0u64; 2];
        let mut tracker = bismuth_frames::Tracker::new(&mut bitmap, 0x20_0000, 64).unwrap();
        tracker.add_usable(0x20_0000, 64).unwrap();
        let mut frames = Frames::wrap(tracker);
        let mut kept = TableFrames::new();
        // Every run in use, a free frame between each, none after the last.
        let mut gaps = Vec::new();
        for _ in 0..crate::frames::TABLE_RUNS {
            kept.keep(frames.allocate().unwrap()).unwrap();
            gaps.push(frames.allocate().unwrap());
        }
        let before = frames.counts();
        // SAFETY: nothing is lent.
        let mut tables =
            unsafe { OwnTables::new(&physical, &mut frames, &mut kept, regions.iter().copied()) };
        assert_eq!(tables.allocate_frame(), None);
        assert!(tables.full);
        assert_eq!(tables.taken, 0);
        // The frame went back to the tracker.
        assert_eq!(frames.counts(), before);
        assert_eq!(kept.runs(), crate::frames::TABLE_RUNS);
        assert_eq!(gaps.len(), crate::frames::TABLE_RUNS);
    }

    #[test]
    fn words_are_lent_only_from_usable_memory_inside_the_reach() {
        // Only refusals can be shown on the development machine, as for
        // `bytes`; each returns before the slice is made.
        let physical = map(2 << 20);
        let regions = listed();
        for (at, words, refusal) in [
            (0x10_0008, 1, Lend::Unaligned(0x10_0008)),
            (0x10_0000, 0, Lend::Outside(0x10_0000)),
            (0x10_0000, u64::MAX, Lend::Outside(0x10_0000)),
            (0x20_0000, 512, Lend::Outside(0x20_0000)),
            (0x1F_F000, 1024, Lend::Outside(0x1F_F000)),
            (0x11_f000, 513, Lend::NotUsable(0x12_0000)),
            (0x13_0000, 512, Lend::NotUsable(0x13_0000)),
            (0x0, 512, Lend::NotUsable(0x0)),
        ] {
            // SAFETY: every case is refused before the slice is made.
            let lent: Result<&'static mut [u64], Lend> =
                unsafe { physical.usable_words(regions.iter().copied(), at, words) };
            assert_eq!(lent.map(|_| ()), Err(refusal), "{at:#x} {words}");
        }
    }
}
