//! The only place a device's registers become usable: [`map`] maps a
//! physical range that is not memory the map covers into the device area
//! (`space`), and [`Registers`], which only [`map`] makes, reads them. As
//! `physical` is for memory, this is for devices: no other code turns a
//! device's address into one it can touch. A mapping of device memory that
//! behaves as memory, such as a frame buffer, is lent once as bytes
//! ([`lend_bytes`]) instead.
//!
//! Device mappings are never unmapped, and their addresses never reused;
//! the physical pages each maps are recorded, and no page is mapped twice
//! (`space::DeviceArea`, of which the kernel has one, lent once by
//! `space::device_area`).

// Host tests exercise mapping refusal; register and byte access run only
// in the kernel.
#![cfg_attr(test, allow(dead_code))]

use bismuth_handoff::Region;
use bismuth_paging::Caching;

// xtask's physical module belongs to the boot stage.
#[cfg(test)]
use crate::kernel_physical::OwnTables;
#[cfg(not(test))]
use crate::physical::OwnTables;
use crate::space::{self, DeviceArea, DeviceError, Planned};

/// A device's registers, mapped uncached into the device area: from
/// `address` for `length` bytes, exactly the bytes the caller asked for
/// (the pages mapped around them reach further, but are not the caller's
/// to read).
pub struct Registers {
    address: u64,
    length: u64,
    planned: Planned,
}

impl Registers {
    /// Where the first byte asked for is mapped.
    pub fn address(&self) -> u64 {
        self.address
    }

    /// Where the pages went and what they map.
    pub fn planned(&self) -> &Planned {
        &self.planned
    }

    /// The 32-bit register `offset` bytes from [`Registers::address`], read
    /// with one aligned volatile load, or refused as [`space::register_at`]
    /// says: [`DeviceError::Register`] unless the four bytes lie wholly
    /// inside the bytes asked for, [`DeviceError::Unaligned`] unless their
    /// address is a multiple of 4.
    ///
    /// # Safety
    ///
    /// The four bytes must be a register of the device that may be read
    /// whole, as one 32-bit load, and reading it must have no effect on the
    /// device the caller has not accounted for (some registers change state
    /// when read). Nothing else may be driving the device meanwhile.
    pub unsafe fn read_u32(&self, offset: u64) -> Result<u32, DeviceError> {
        let at = space::register_at(self.address, self.length, offset)?;
        // SAFETY: `register_at` accepted `at`, so its four bytes lie wholly
        // inside the `length` bytes `map` was asked for from `address`,
        // which lie inside the pages it mapped, present, readable and
        // uncached, at addresses of the device area nothing else uses (each
        // handed out once, never unmapped); and `at` itself is a multiple
        // of 4, as `read_volatile` requires of a `*const u32`, whatever byte
        // the range started on. Volatile, so the load is made exactly once
        // and not merged or moved; by the contract the read is the
        // caller's to make.
        Ok(unsafe { (at as *const u32).read_volatile() })
    }

    /// Writes `value` to the 32-bit register `offset` bytes from
    /// [`Registers::address`] with one aligned volatile store, or refuses
    /// exactly as [`Registers::read_u32`] does, by the same
    /// [`space::register_at`], before anything is written.
    ///
    /// # Safety
    ///
    /// The four bytes must be a register of the device that may be written
    /// whole, as one 32-bit store, and `value` must be one the device takes
    /// there with no effect the caller has not accounted for (a write can
    /// start, stop or reconfigure the device, or end an interrupt). Nothing
    /// else may be driving the device meanwhile.
    pub unsafe fn write_u32(&self, offset: u64, value: u32) -> Result<(), DeviceError> {
        let at = space::register_at(self.address, self.length, offset)?;
        // SAFETY: as for `read_u32`: `register_at` accepted `at`, inside the
        // bytes asked for, in pages `map` mapped present, writable and
        // uncached at device-area addresses nothing else uses, and a
        // multiple of 4 as `write_volatile` requires of a `*mut u32`.
        // Volatile, so the store is made exactly once, in program order
        // with the other volatile accesses; by the contract the write is
        // the caller's to make.
        unsafe { (at as *mut u32).write_volatile(value) };
        Ok(())
    }

    /// The address of the 32-bit register `offset` bytes in, checked as
    /// [`Registers::write_u32`] checks it, for a handler that writes it
    /// later without these registers at hand: the local interrupt
    /// controller's end of interrupt. Nothing is read or written here.
    pub fn register_address(&self, offset: u64) -> Result<u64, DeviceError> {
        space::register_at(self.address, self.length, offset)
    }
}

/// Lends the bytes a mapping was asked for, from [`Registers::address`]
/// for its length, as ordinary memory the kernel may read and write for as
/// long as it runs. Takes the [`Registers`], the mapping's only handle, so
/// the bytes are lent at most once and nothing reads them as registers
/// afterwards. The writes are not volatile: the compiler may merge or drop
/// a write that a later one replaces, which for memory such as a frame
/// buffer only changes how it gets to the same contents.
///
/// # Safety
///
/// The device memory must behave as memory: every byte may be read and
/// written in any size and order, and a read has no side effect and gives
/// back what was last written (a frame buffer does; most registers do
/// not). Nothing outside the kernel may use that physical memory while the
/// kernel runs (the firmware, whose boot services have ended, among them).
/// Inside the kernel nothing else maps it, and that needs no promise: the
/// map of physical memory does not reach it and no other device mapping
/// covers its pages, since [`map`] refuses both (`space::plan`) against
/// the kernel's one device area.
pub unsafe fn lend_bytes(registers: Registers) -> Option<&'static mut [u8]> {
    let length = usize::try_from(registers.length).ok()?;
    // SAFETY: `map` mapped every page around the `length` bytes from
    // `address`, present, readable, writable and uncached, at addresses of
    // the device area that are handed out once and never unmapped or
    // reused, so the bytes stay mapped for as long as the kernel runs:
    // `'static`. They are this mapping's alone: `map` is the one way to a
    // `Registers` and records every physical page it maps in the device
    // area it is given, and outside the tests there is one device area,
    // the kernel's, lent once from its static (`space::device_area`; its
    // constructor is private), so every mapping made is in that one
    // record. `map` refused this range if an earlier mapping covered any
    // of its pages, and refuses any later one that would; the map of
    // physical memory does not reach them either.
    // The mapping is less than the device area's 512 GiB, far below
    // `isize::MAX`, and does not wrap. `registers` is consumed, so this is
    // the only slice made from it, and by the contract the memory behaves
    // as memory that nothing outside the kernel uses.
    Some(unsafe { core::slice::from_raw_parts_mut(registers.address as *mut u8, length) })
}

/// Maps the `length` bytes of device memory from physical address `start`
/// under the kernel's top-level table `root`, through `tables`: at the next
/// addresses of `area`, rounded out to whole pages, readable and writable,
/// never executable, uncached. Refused, before anything changes, as
/// [`space::plan`] says, a range over a device mapped before among its
/// refusals; once accepted, the addresses and the physical pages are the
/// mapping's for good, even if mapping then fails part way
/// (`space::commit`). Its table frames' tokens go to the kernel's record of
/// table frames; a frame that record has no room for is refused as
/// [`DeviceError::TablesFull`].
///
/// No translation needs flushing: every entry written was not present, and
/// the processor caches no translation from an entry that is not present,
/// so the first access walks the tables as written (SDM vol. 3A ch. 4,
/// "Invalidation of TLBs and Paging-Structure Caches", "Optional
/// Invalidation").
pub fn map<R: Iterator<Item = Region> + Clone>(
    tables: &mut OwnTables<'_, '_, R>,
    root: u64,
    area: &mut DeviceArea,
    regions: R,
    reach: u64,
    start: u64,
    length: u64,
) -> Result<Registers, DeviceError> {
    let planned = space::plan(area, regions, reach, start, length)?;
    space::commit(area, &planned)?;
    let mapped = bismuth_paging::map_with_caching(
        tables,
        root,
        planned.virtual_start(),
        planned.physical_start(),
        planned.length(),
        space::DEVICE_PERMISSIONS,
        Caching::Uncached,
    );
    if let Some(at) = tables.refused {
        return Err(DeviceError::NotLent(at));
    }
    if tables.full {
        return Err(DeviceError::TablesFull(crate::frames::TABLE_RUNS as u64));
    }
    match mapped {
        Ok(()) => {}
        Err(bismuth_paging::Error::OutOfFrames) => return Err(DeviceError::NoFrame),
        Err(_) => return Err(DeviceError::Refused(planned.virtual_start())),
    }
    Ok(Registers {
        address: planned.address(),
        length,
        planned,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frames::{Frames, TableFrames};
    use crate::kernel_physical::Physical;
    use bismuth_frames::{Counts, Tracker};
    use bismuth_handoff::{Kind, PhysicalMap};

    #[test]
    fn failed_mapping_keeps_frames_and_the_whole_rounded_reservation() {
        // As in physical.rs's refusal-only fixture, no host table memory
        // exists: root and every allocatable frame are at/past the reach.
        // Lending returns scratch before making a pointer, even for kept
        // frames. Two allocations then exhaust the tracker while descending
        // to the first page; this does not prove a mapped page prefix.
        let physical = Physical::new(PhysicalMap {
            base: space::MAP_BASE,
            reach: 0x20_0000,
        })
        .unwrap();
        let regions = [Region {
            start: 0x20_0000,
            pages: 2,
            kind: Kind::Usable,
        }];
        let root = 0x20_2000;
        let mut bitmap = [0u64; 2];
        let mut tracker = Tracker::new(&mut bitmap, 0x20_0000, 2).unwrap();
        tracker.add_usable(0x20_0000, 2).unwrap();
        let mut frames = Frames::wrap(tracker);
        let mut kept = TableFrames::new();
        let mut area = DeviceArea::new();
        assert_eq!(frames.counts().in_use, 0);
        assert_eq!(frames.counts().free, 2);
        assert_eq!(frames.recount(), frames.counts());
        {
            // SAFETY: only refusals can occur: root and both tracker
            // frames lie at/past the validated reach. No slice through the
            // physical map is made and no device memory is accessed.
            let mut tables = unsafe {
                OwnTables::new(&physical, &mut frames, &mut kept, regions.iter().copied())
            };
            // Starts inside page 0, ends inside page 3: all four pages,
            // including the unattempted tail, must remain reserved.
            let result = map(
                &mut tables,
                root,
                &mut area,
                regions.iter().copied(),
                physical.reach(),
                0x40_0123,
                0x3000,
            );
            assert_eq!(result.err(), Some(DeviceError::NotLent(root)));
            assert_eq!(tables.refused, Some(root));
            assert_eq!(tables.taken, 2);
            assert!(!tables.full);
        }
        let retained = Counts {
            covered: 2,
            usable: 2,
            free: 0,
            in_use: 2,
        };
        assert_eq!(frames.counts(), retained);
        assert_eq!(frames.recount(), retained);
        assert!(kept.holds(0x20_0000));
        assert!(kept.holds(0x20_1000));
        assert!(!kept.holds(root));
        assert_eq!(kept.runs(), 1);
        assert_eq!(area.ranges(), 1);
        let next = space::plan(
            &area,
            regions.iter().copied(),
            physical.reach(),
            0x40_4000,
            1,
        )
        .unwrap();
        assert_eq!(next.virtual_start(), space::DEVICE_BASE + 0x4000);
        // Each page is checked twice through actual map, with a fresh
        // lender so a stale refusal cannot conceal a mapping attempt.
        for _ in 0..2 {
            for page in [0x40_0000, 0x40_1000, 0x40_2000, 0x40_3000] {
                {
                    // SAFETY: the same refusal-only addresses as above;
                    // even a broken overlap check cannot lend host memory.
                    let mut tables = unsafe {
                        OwnTables::new(&physical, &mut frames, &mut kept, regions.iter().copied())
                    };
                    assert_eq!(
                        map(
                            &mut tables,
                            root,
                            &mut area,
                            regions.iter().copied(),
                            physical.reach(),
                            page,
                            0x1000,
                        )
                        .err(),
                        Some(DeviceError::Mapped(page))
                    );
                    assert_eq!(tables.taken, 0);
                    assert_eq!(tables.refused, None);
                    assert!(!tables.full);
                }
                assert_eq!(frames.counts(), retained);
                assert_eq!(frames.recount(), retained);
                assert!(kept.holds(0x20_0000));
                assert!(kept.holds(0x20_1000));
                assert_eq!(kept.runs(), 1);
                assert_eq!(area.ranges(), 1);
                assert_eq!(
                    space::plan(
                        &area,
                        regions.iter().copied(),
                        physical.reach(),
                        0x40_4000,
                        1,
                    ),
                    Ok(next)
                );
            }
        }
    }
}
