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

// `xtask` tests only the arithmetic; the reads and writes run in the kernel.
#![cfg_attr(test, allow(dead_code))]

use bismuth_handoff::PhysicalMap;
use bismuth_paging::PhysicalMemory;

/// A physical address the map does not reach.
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

    /// Entry `index` of the address table at `physical`, read through the
    /// map, or [`Outside`] if the table is not on a page, the index not
    /// below 512, or the table outside the map.
    ///
    /// # Safety
    ///
    /// `physical` must be a table the processor uses, which lies in memory
    /// the boot stage maps (its own tables, or the firmware's, all in memory
    /// the map covers). Nothing writes it but the processor, which may set
    /// accessed and dirty bits meanwhile.
    pub unsafe fn read_entry(&self, physical: u64, index: u64) -> Result<u64, Outside> {
        if !physical.is_multiple_of(4096) || index >= 512 {
            return Err(Outside { physical });
        }
        let address = self.address(physical, 4096)?;
        // SAFETY: by the contract the table is mapped and readable through
        // the map; the entry is 8-byte aligned and inside the 4 KiB just
        // checked to lie inside the reach. Volatile, since the processor
        // may write it.
        Ok(unsafe { ((address + index * 8) as *const u64).read_volatile() })
    }

    /// Copies the 512 entries of the address table at `physical`, read
    /// through the map, into `table`, or gives [`Outside`] as
    /// [`Physical::read_entry`] does, leaving `table` as it was.
    ///
    /// # Safety
    ///
    /// As for [`Physical::read_entry`].
    pub unsafe fn read_table(&self, physical: u64, table: &mut [u64; 512]) -> Result<(), Outside> {
        self.address(physical, 4096)?;
        for (index, entry) in (0u64..).zip(table.iter_mut()) {
            // SAFETY: the caller's contract is the one `read_entry` needs.
            *entry = unsafe { self.read_entry(physical, index) }?;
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
}

/// The address tables in use, read through the map for
/// `bismuth_paging::translate`, which only reads. Each table asked for is
/// copied out; one outside the map reads as empty and is remembered.
pub struct Tables<'a> {
    physical: &'a Physical,
    copy: [u64; 512],
    /// The first table asked for that lies outside the map.
    pub outside: Option<Outside>,
}

impl<'a> Tables<'a> {
    /// A reader of the tables under the top-level table in CR3.
    ///
    /// # Safety
    ///
    /// Only for `bismuth_paging::translate` from the top-level table in
    /// CR3, which asks only for that table and the tables its entries lead
    /// to: each a table the processor uses, as [`Physical::read_table`]
    /// requires.
    pub unsafe fn new(physical: &'a Physical) -> Self {
        Tables {
            physical,
            copy: [0; 512],
            outside: None,
        }
    }
}

impl PhysicalMemory for Tables<'_> {
    /// None: reading the tables never needs a frame.
    fn allocate_frame(&mut self) -> Option<u64> {
        None
    }

    fn table(&mut self, address: u64) -> &mut [u64; 512] {
        // SAFETY: by `Tables::new`'s contract, `address` is a table the
        // processor uses.
        if let Err(outside) = unsafe { self.physical.read_table(address, &mut self.copy) } {
            self.copy = [0; 512];
            self.outside.get_or_insert(outside);
        }
        &mut self.copy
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
}
