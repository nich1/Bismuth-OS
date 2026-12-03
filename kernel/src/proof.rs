//! The kernel's own proof of the map of physical memory, apart from the
//! reads and writes it makes: that the top-level table read through the
//! map is the processor's, the walk of every entry under the map's
//! top-level entry against the hand-off's regions, what its own code must
//! translate to, which free frame it writes to, the write test, and which
//! block it can find that holds no memory (for a deliberate fault).
//! `kernel/src/main.rs` makes the reads through `physical`.
//!
//! This file has no hardware code, so `xtask` also compiles it on the
//! development machine (with `#[path]`) and runs the tests at the bottom.
//! Entry layouts are the Intel SDM vol. 3A ch. 4, "4-Level Paging and
//! 5-Level Paging", the tables "Format of a PML4 Entry (PML4E) that
//! References a Page-Directory-Pointer Table", "Format of a
//! Page-Directory-Pointer-Table Entry (PDPTE) that References a Page
//! Directory" and "Format of a Page-Directory Entry that Maps a 2-MByte
//! Page".

use bismuth_handoff::{Handoff, Kind};
use bismuth_paging::{LARGE_PAGE_SIZE, PAGE_SIZE, Permissions};

/// Present, bit 0 of every entry.
const PRESENT: u64 = 1;
/// Read/write, bit 1: writes are allowed (in an upper-level entry, below
/// it).
const WRITABLE: u64 = 1 << 1;
/// Accessed, bit 5, which the processor sets when it uses an entry.
const ACCESSED: u64 = 1 << 5;
/// Dirty, bit 6 of an entry that maps a page, which the processor sets
/// when the page is written.
const DIRTY: u64 = 1 << 6;
/// Page size, bit 7 of a directory-pointer or directory entry.
const PAGE_SIZE_BIT: u64 = 1 << 7;
/// Execute-disable, bit 63.
const NO_EXECUTE: u64 = 1 << 63;
/// The address an entry that references a table points to: bits 51:12.
const ADDRESS: u64 = 0x000F_FFFF_FFFF_F000;
/// The address of a 2 MiB page: bits 51:21.
const LARGE_ADDRESS: u64 = 0x000F_FFFF_FFE0_0000;
/// Every bit the boot stage, through the `paging` library, may leave in an
/// entry that references a table (present, writable, the address), and the
/// accessed bit the processor may add.
const TABLE_BITS: u64 = PRESENT | WRITABLE | ACCESSED | ADDRESS;
/// Every bit it may leave in an entry of the map that maps a 2 MiB page
/// (present, writable, page size, execute-disable, the address), and the
/// accessed and dirty bits the processor may add.
const PAGE_BITS: u64 =
    PRESENT | WRITABLE | ACCESSED | DIRTY | PAGE_SIZE_BIT | NO_EXECUTE | LARGE_ADDRESS;
/// What one top-level entry maps: 512 GiB.
const TOP_SPAN: u64 = 1 << 39;
/// What one directory maps: 1 GiB.
const GIB: u64 = 1 << 30;

/// A way the map is not what the hand-off says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProofError {
    /// The hand-off lists no usable page other than page 0 to write to.
    NoFreeFrame,
    /// Looked up through itself, the map's address of the top-level table
    /// at this physical address does not lead back to it: the table read
    /// through the map is not the one the processor uses.
    NotProcessors(u64),
    /// The map at this base does not start at a top-level entry, or its
    /// reach does not fit in one.
    NotOneEntry(u64),
    /// The reach, this many bytes, is not the end of the 2 MiB block
    /// holding the end of the covered memory the hand-off lists.
    ReachWrong(u64),
    /// The kernel's code at this address is not mapped. Stays because
    /// [`check_code`] must say something when the lookup finds nothing; in
    /// the kernel's order it runs after the walk has proved the map, so a
    /// table it reads leads where the processor's does, and the code is
    /// running.
    CodeNotMapped(u64),
    /// The kernel's code reaches this physical address, which is not the
    /// kernel's memory, or may be written or not run.
    CodeWrong(u64),
    /// The top-level entry the map's base lies under is not present.
    /// Stays because [`check_map`] stands on its own; in the kernel's order
    /// the check that the top-level table is the processor's has already
    /// looked up an address under this entry.
    NoMapEntry,
    /// A table at this physical address is outside the map.
    OutsideMap(u64),
    /// The entry for this address of the map is a 1 GiB page, or a table
    /// where a 2 MiB page should be.
    NotLarge(u64),
    /// The 2 MiB block at this address of the map holds covered memory the
    /// hand-off lists but is not mapped.
    Missing(u64),
    /// The 2 MiB block at this address of the map is mapped but holds no
    /// covered memory the hand-off lists.
    Extra(u64),
    /// This address of the map, at or past the base plus the reach, is
    /// mapped.
    PastReach(u64),
    /// The block at this address of the map leads to another physical
    /// address than its own.
    Elsewhere(u64),
    /// An entry on the way to this address of the map does not allow
    /// writes.
    NotWritable(u64),
    /// The block at this address of the map may be run.
    Executable(u64),
    /// An entry on the way to this address of the map has a bit set that
    /// the boot stage does not set.
    ExtraBits(u64),
    /// The pattern written at this physical address did not read back.
    Pattern(u64),
    /// What was there before did not read back at this physical address.
    Restore(u64),
}

/// What went wrong, as the text after `BISMUTH KERNEL PHYSICAL MAP ERROR: `,
/// and the address to print after it, if there is one.
pub fn reason(error: ProofError) -> (&'static str, Option<u64>) {
    match error {
        ProofError::NoFreeFrame => ("no usable page to write to", None),
        ProofError::NotProcessors(at) => (
            "the top-level table read through the map is not the processor's at",
            Some(at),
        ),
        ProofError::NotOneEntry(at) => (
            "the map is not one top-level entry's from its start at",
            Some(at),
        ),
        ProofError::ReachWrong(reach) => (
            "the reach is not the end of the covered memory:",
            Some(reach),
        ),
        ProofError::CodeNotMapped(at) => ("the kernel's code is not mapped at", Some(at)),
        ProofError::CodeWrong(at) => ("the kernel's code is not its own memory at", Some(at)),
        ProofError::NoMapEntry => ("no top-level entry for the map", None),
        ProofError::OutsideMap(at) => ("a table is outside the map at", Some(at)),
        ProofError::NotLarge(at) => ("not a 2 MiB page at", Some(at)),
        ProofError::Missing(at) => ("a block of covered memory is not mapped at", Some(at)),
        ProofError::Extra(at) => ("a block holding no covered memory is mapped at", Some(at)),
        ProofError::PastReach(at) => ("the map reaches past its reach at", Some(at)),
        ProofError::Elsewhere(at) => ("a block leads elsewhere at", Some(at)),
        ProofError::NotWritable(at) => ("the map is not writable at", Some(at)),
        ProofError::Executable(at) => ("the map is executable at", Some(at)),
        ProofError::ExtraBits(at) => ("an entry has bits the boot stage does not set at", Some(at)),
        ProofError::Pattern(at) => ("the pattern did not read back at", Some(at)),
        ProofError::Restore(at) => ("the old contents did not read back at", Some(at)),
    }
}

/// The page to write to: the last page of the usable region highest in
/// memory, never page 0. Usable memory is conventional memory the firmware
/// gave up, which nothing uses; boot-services memory still holds the
/// firmware's lower tables and interrupt table, so it is not a candidate.
pub fn free_frame(handoff: &Handoff) -> Option<u64> {
    handoff
        .regions()
        .filter(|region| region.kind == Kind::Usable)
        .map(|region| region.end().saturating_sub(PAGE_SIZE))
        .filter(|&page| page != 0)
        .last()
}

/// The first 2 MiB block below `reach` that no region of a kind the map
/// covers touches, so the map leaves it out, if there is one. A loop of
/// blocks times regions: only the `fault-read-hole` kernel runs it.
pub fn hole(handoff: &Handoff, reach: u64) -> Option<u64> {
    (0..reach).step_by(LARGE_PAGE_SIZE as usize).find(|&block| {
        !handoff.regions().any(|region| {
            region.kind.in_physical_map()
                && region.start < block.saturating_add(LARGE_PAGE_SIZE)
                && block < region.end()
        })
    })
}

/// Checks what the kernel's code at `address` translated to: run but not
/// written, in a region the hand-off lists as the kernel's. Returns the
/// physical address.
pub fn check_code(
    handoff: &Handoff,
    address: u64,
    found: Option<(u64, Permissions)>,
) -> Result<u64, ProofError> {
    let (physical, permissions) = found.ok_or(ProofError::CodeNotMapped(address))?;
    let own = handoff.regions().any(|region| {
        region.kind == Kind::Kernel && region.start <= physical && physical < region.end()
    });
    if !own || !permissions.execute || permissions.write {
        return Err(ProofError::CodeWrong(physical));
    }
    Ok(physical)
}

/// Checks what the map's address of the top-level table at physical
/// address `root` translated to, looked up from the table read through the
/// map: it must lead back to `root`, or the table read is not the one the
/// processor uses (the hand-off's base is not where the map is).
pub fn check_root(root: u64, found: Option<(u64, Permissions)>) -> Result<(), ProofError> {
    match found {
        Some((physical, _)) if physical == root => Ok(()),
        _ => Err(ProofError::NotProcessors(root)),
    }
}

/// The 2 MiB blocks of the gigabyte from physical address `start` that a
/// region of `handoff` of a kind the map covers touches, one bit each: 512
/// bits in 64 bytes.
fn covered(handoff: &Handoff, start: u64) -> [u64; 8] {
    let mut bits = [0u64; 8];
    let end = start + GIB;
    for region in handoff.regions() {
        let (from, to) = (region.start.max(start), region.end().min(end));
        if !region.kind.in_physical_map() || from >= to {
            continue;
        }
        // `start <= from < to <= start + 1 GiB`, so both are below 512.
        for block in (from - start) / LARGE_PAGE_SIZE..=(to - 1 - start) / LARGE_PAGE_SIZE {
            bits[(block / 64) as usize] |= 1 << (block % 64);
        }
    }
    bits
}

/// Walks every entry under the map's top-level entry in the top-level
/// table at physical address `root`, reading single entries with `read`
/// (the table's physical address and the entry's index; `None` outside
/// the map), and holds them to `handoff`'s regions and the map's `base`
/// and `reach`. Returns the tables (the directory-pointer table and the
/// directories) and the 2 MiB pages found.
///
/// The map must start at a top-level entry and fit in it, and the reach
/// must be the end of the block holding the end of the covered memory.
/// Each entry on the way to a page must reference a table, allow writes and
/// carry no bit the boot stage does not set but the accessed bit. Then, one
/// directory at a time, with the blocks the covered regions touch in that
/// gigabyte marked first: each 2 MiB block below the reach must be mapped
/// exactly when it is marked, as a 2 MiB page leading to its own physical
/// address, writable, not executable, with no other bit but the accessed
/// and dirty bits; nothing at or past the reach may be mapped. The regions
/// come from the final memory map and the map from an earlier reading, so a
/// covered block that is not mapped is refused, never let through.
pub fn check_map(
    handoff: &Handoff,
    base: u64,
    reach: u64,
    root: u64,
    mut read: impl FnMut(u64, u64) -> Option<u64>,
) -> Result<(u64, u64), ProofError> {
    if !base.is_multiple_of(TOP_SPAN) || reach > TOP_SPAN {
        return Err(ProofError::NotOneEntry(base));
    }
    let end_of_memory = handoff
        .regions()
        .filter(|region| region.kind.in_physical_map())
        .map(|region| region.end())
        .max()
        .unwrap_or(0);
    if end_of_memory == 0 || end_of_memory.next_multiple_of(LARGE_PAGE_SIZE) != reach {
        return Err(ProofError::ReachWrong(reach));
    }
    let mut entry =
        |table: u64, index: u64| read(table, index).ok_or(ProofError::OutsideMap(table));
    // An upper-level entry: present, referencing a table, writable, and
    // no other bit.
    let upper = |entry: u64, at: u64| {
        if entry & PAGE_SIZE_BIT != 0 {
            Err(ProofError::NotLarge(at))
        } else if entry & WRITABLE == 0 {
            Err(ProofError::NotWritable(at))
        } else if entry & !TABLE_BITS != 0 {
            Err(ProofError::ExtraBits(at))
        } else {
            Ok(entry & ADDRESS)
        }
    };
    // A top-level entry covers 512 GiB: bits 47:39 index it.
    let top = entry(root, (base >> 39) & 0x1FF)?;
    if top & PRESENT == 0 {
        return Err(ProofError::NoMapEntry);
    }
    let pointers = upper(top, base)?;
    let (mut tables, mut blocks) = (1, 0);
    for gigabyte in 0..512 {
        let start = gigabyte * GIB;
        let at = base + start;
        let marked = if start < reach {
            covered(handoff, start)
        } else {
            [0; 8]
        };
        let pointer = entry(pointers, gigabyte)?;
        if pointer & PRESENT == 0 {
            // The first marked block, a word at a time.
            if let Some((word, bits)) = (0u64..).zip(marked).find(|&(_, bits)| bits != 0) {
                let block = word * 64 + u64::from(bits.trailing_zeros());
                return Err(ProofError::Missing(at + block * LARGE_PAGE_SIZE));
            }
            continue;
        }
        if start >= reach {
            return Err(ProofError::PastReach(at));
        }
        let directory = upper(pointer, at)?;
        tables += 1;
        for block in 0..512u64 {
            let physical = start + block * LARGE_PAGE_SIZE;
            let at = base + physical;
            let marked = marked[(block / 64) as usize] & 1 << (block % 64) != 0;
            let page = entry(directory, block)?;
            if page & PRESENT == 0 {
                if marked {
                    return Err(ProofError::Missing(at));
                }
                continue;
            }
            if physical >= reach {
                return Err(ProofError::PastReach(at));
            }
            if !marked {
                return Err(ProofError::Extra(at));
            }
            if page & PAGE_SIZE_BIT == 0 {
                return Err(ProofError::NotLarge(at));
            }
            if page & WRITABLE == 0 {
                return Err(ProofError::NotWritable(at));
            }
            if page & NO_EXECUTE == 0 {
                return Err(ProofError::Executable(at));
            }
            if page & LARGE_ADDRESS != physical {
                return Err(ProofError::Elsewhere(at));
            }
            if page & !PAGE_BITS != 0 {
                return Err(ProofError::ExtraBits(at));
            }
            blocks += 1;
        }
    }
    Ok((tables, blocks))
}

/// The pattern for the eight bytes at `physical`: different at every
/// offset, so a write landing in the wrong place shows.
pub fn pattern(physical: u64) -> u64 {
    0xB15A_0000_0000_0000 ^ physical.rotate_left(17) ^ 0x0000_5A5A_A5A5_0000
}

/// Writes [`pattern`] to every eight bytes of the 4 KiB page at `frame`
/// with `write`, reads them all back with `read`, then writes back what was
/// there and reads that back too.
pub fn write_test(
    frame: u64,
    mut read: impl FnMut(u64) -> u64,
    mut write: impl FnMut(u64, u64),
) -> Result<(), ProofError> {
    let at = |index: u64| frame + index * 8;
    let mut saved = [0u64; 512];
    for (index, word) in (0u64..).zip(saved.iter_mut()) {
        *word = read(at(index));
    }
    for index in 0..512 {
        write(at(index), pattern(at(index)));
    }
    let mut result = Ok(());
    for index in 0..512 {
        if read(at(index)) != pattern(at(index)) && result.is_ok() {
            result = Err(ProofError::Pattern(at(index)));
        }
    }
    // Put back what was there whatever happened. By reference: the 4 KiB
    // array moved by value is copied onto the stack, several times without
    // optimisation.
    for (index, &word) in (0u64..).zip(saved.iter()) {
        write(at(index), word);
    }
    for (index, &word) in (0u64..).zip(saved.iter()) {
        if read(at(index)) != word && result.is_ok() {
            result = Err(ProofError::Restore(at(index)));
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::collections::BTreeMap;

    const BASE: u64 = 0xFFFF_8000_0000_0000;
    const MIB: u64 = 1 << 20;

    /// A version 1.1 structure written byte by byte as `docs/handoff.md`
    /// lays it out, with a map of `reach` bytes.
    fn structure(reach: u64, regions: &[(u64, u64, u32)]) -> Vec<u8> {
        let length = 40 + 24 * regions.len() as u32;
        let mut bytes = b"BISMHAND".to_vec();
        bytes.extend(1u16.to_le_bytes());
        bytes.extend(1u16.to_le_bytes());
        bytes.extend(length.to_le_bytes());
        bytes.extend(40u32.to_le_bytes());
        bytes.extend((regions.len() as u32).to_le_bytes());
        bytes.extend(BASE.to_le_bytes());
        bytes.extend(reach.to_le_bytes());
        for &(start, pages, kind) in regions {
            bytes.extend(start.to_le_bytes());
            bytes.extend(pages.to_le_bytes());
            bytes.extend(kind.to_le_bytes());
            bytes.extend([0; 4]);
        }
        bytes
    }

    /// Like QEMU with memory above 4 GiB: usable and kernel memory below
    /// 2 GiB, a reserved window and a device below 4 GiB, usable memory at
    /// 4 GiB.
    fn layout() -> Vec<u8> {
        structure(
            5 << 30,
            &[
                (0, 0x10, 1),
                (0x10_000, 0x10, 2),
                (0x20_000, 0x7_FFE0, 3),
                (0xE000_0000, 0x1_0000, 10),
                (0xFFC0_0000, 0x400, 8),
                (1 << 32, 0x4_0000, 1),
            ],
        )
    }

    #[test]
    fn the_frame_written_is_the_last_usable_page_highest_in_memory() {
        let bytes = layout();
        let handoff = Handoff::read(&bytes).unwrap();
        assert_eq!(free_frame(&handoff), Some((5 << 30) - 4096));
        // Never page 0, and never boot-services memory.
        let bytes = structure(2 * MIB, &[(0, 1, 1), (4096, 16, 3)]);
        assert_eq!(free_frame(&Handoff::read(&bytes).unwrap()), None);
        let bytes = structure(2 * MIB, &[(0, 2, 1), (8192, 16, 3)]);
        assert_eq!(free_frame(&Handoff::read(&bytes).unwrap()), Some(4096));
    }

    #[test]
    fn the_hole_is_the_first_block_no_mapped_region_touches() {
        let bytes = layout();
        let handoff = Handoff::read(&bytes).unwrap();
        // Boot-services memory ends at 0x20_000 + 0x7_FFE0 pages = 2 GiB;
        // the reserved window and the device do not count.
        assert_eq!(hole(&handoff, 5 << 30), Some(2 << 30));
        // A region that touches a block at all keeps it out.
        let bytes = structure(
            6 * MIB,
            &[(0, 1, 1), (4 * MIB - 4096, 1, 1), (4 * MIB, 512, 1)],
        );
        assert_eq!(hole(&Handoff::read(&bytes).unwrap(), 6 * MIB), None);
        // Reserved memory, a device and persistent memory in a block do not
        // keep it out of the hole: the map leaves them out.
        for kind in [10, 8, 9] {
            let bytes = structure(6 * MIB, &[(0, 1, 1), (2 * MIB, 1, kind), (4 * MIB, 512, 1)]);
            assert_eq!(
                hole(&Handoff::read(&bytes).unwrap(), 6 * MIB),
                Some(2 * MIB),
                "kind {kind}"
            );
        }
        let bytes = structure(6 * MIB, &[(0, 1, 1), (4 * MIB, 512, 1)]);
        assert_eq!(
            hole(&Handoff::read(&bytes).unwrap(), 6 * MIB),
            Some(2 * MIB)
        );
    }

    const CODE: Permissions = Permissions {
        write: false,
        execute: true,
    };
    const MAPPED: Permissions = Permissions {
        write: true,
        execute: false,
    };

    #[test]
    fn the_kernels_code_must_be_its_own_memory_and_only_runnable() {
        let bytes = layout();
        let handoff = Handoff::read(&bytes).unwrap();
        let address = 0xFFFF_FFFF_8000_1000;
        assert_eq!(
            check_code(&handoff, address, Some((0x10_123, CODE))),
            Ok(0x10_123)
        );
        assert_eq!(
            check_code(&handoff, address, None),
            Err(ProofError::CodeNotMapped(address))
        );
        // Usable memory, boot-services memory, past the region's end.
        for physical in [0x1000, 0x20_000, 0x1F_FFF + 1] {
            assert_eq!(
                check_code(&handoff, address, Some((physical, CODE))),
                Err(ProofError::CodeWrong(physical))
            );
        }
        for permissions in [
            MAPPED,
            Permissions {
                write: true,
                execute: true,
            },
        ] {
            assert_eq!(
                check_code(&handoff, address, Some((0x10_000, permissions))),
                Err(ProofError::CodeWrong(0x10_000))
            );
        }
    }

    #[test]
    fn the_top_level_table_must_lead_back_to_itself() {
        assert_eq!(check_root(0x1000, Some((0x1000, MAPPED))), Ok(()));
        // What it allows does not matter, only where it leads.
        assert_eq!(check_root(0x1000, Some((0x1000, CODE))), Ok(()));
        for found in [None, Some((0x2000, MAPPED)), Some((0x1008, MAPPED))] {
            assert_eq!(
                check_root(0x1000, found),
                Err(ProofError::NotProcessors(0x1000)),
                "{found:?}"
            );
        }
    }

    /// Where the walk's map reaches: 1 GiB and 4 MiB.
    const REACH: u64 = GIB + 4 * MIB;

    /// The hand-off for the walk's map, with `reach`: usable memory over
    /// the first 8 MiB, reserved memory at 8 MiB, boot-services memory over
    /// the 4 MiB from 1 GiB, and a device at 12 MiB.
    fn walked_handoff(reach: u64) -> Vec<u8> {
        structure(
            reach,
            &[
                (0, 0x800, 1),
                (8 * MIB, 0x200, 10),
                (12 * MIB, 0x100, 8),
                (GIB, 0x400, 3),
            ],
        )
    }

    /// An entry of the map for the 2 MiB page at `physical`, as the boot
    /// stage writes it: present, writable, page size, not executable.
    fn page(physical: u64) -> u64 {
        physical | 1 << 63 | 1 << 7 | 0b11
    }

    /// The map the boot stage builds for [`walked_handoff`], by physical
    /// address: a top-level table at 0x1000 with entry 256, a
    /// directory-pointer table at 0x2000 with directories at 0x3000
    /// (gigabyte 0, blocks 0 to 3) and 0x4000 (gigabyte 1, blocks 0 and 1).
    fn walked() -> BTreeMap<u64, [u64; 512]> {
        let mut root = [0; 512];
        root[256] = 0x2000 | 0b11;
        let mut pointers = [0; 512];
        pointers[0] = 0x3000 | 0b11;
        pointers[1] = 0x4000 | 0b11;
        let mut low = [0; 512];
        for (i, entry) in low.iter_mut().take(4).enumerate() {
            *entry = page(i as u64 * 2 * MIB);
        }
        let mut high = [0; 512];
        for (i, entry) in high.iter_mut().take(2).enumerate() {
            *entry = page(GIB + i as u64 * 2 * MIB);
        }
        BTreeMap::from([
            (0x1000, root),
            (0x2000, pointers),
            (0x3000, low),
            (0x4000, high),
        ])
    }

    /// An entry of `memory`'s tables, as `check_map` reads it.
    fn entry_of(memory: &BTreeMap<u64, [u64; 512]>) -> impl FnMut(u64, u64) -> Option<u64> + '_ {
        |table, index| memory.get(&table).map(|entries| entries[index as usize])
    }

    /// The walk of `memory` against [`walked_handoff`] with `reach`, from
    /// the base the boot stage uses.
    fn walk(memory: &BTreeMap<u64, [u64; 512]>, reach: u64) -> Result<(u64, u64), ProofError> {
        let bytes = walked_handoff(reach);
        let handoff = Handoff::read(&bytes).unwrap();
        check_map(&handoff, BASE, reach, 0x1000, entry_of(memory))
    }

    /// The walk of the map changed by `change`.
    fn walk_changed(
        change: impl FnOnce(&mut BTreeMap<u64, [u64; 512]>),
    ) -> Result<(u64, u64), ProofError> {
        let mut memory = walked();
        change(&mut memory);
        walk(&memory, REACH)
    }

    /// Sets entry `index` of the table at `table` to `value`.
    fn set(table: u64, index: usize, value: u64) -> impl FnOnce(&mut BTreeMap<u64, [u64; 512]>) {
        move |memory| memory.get_mut(&table).unwrap()[index] = value
    }

    #[test]
    fn the_map_the_boot_stage_builds_passes_the_walk() {
        assert_eq!(walk(&walked(), REACH), Ok((3, 6)));
        // With the accessed bit in every entry and the dirty bit in the
        // pages, which the processor sets.
        let mut memory = walked();
        for entries in memory.values_mut() {
            for entry in entries.iter_mut().filter(|entry| **entry & 1 != 0) {
                *entry |= 1 << 5;
                if *entry & 1 << 7 != 0 {
                    *entry |= 1 << 6;
                }
            }
        }
        assert_eq!(walk(&memory, REACH), Ok((3, 6)));
        // The entry the base lies under, not a fixed one.
        let mut memory = walked();
        let mut moved = [0; 512];
        moved[300] = memory[&0x1000][256];
        memory.insert(0x5000, moved);
        let bytes = walked_handoff(REACH);
        let handoff = Handoff::read(&bytes).unwrap();
        assert_eq!(
            check_map(
                &handoff,
                0xFFFF_9600_0000_0000,
                REACH,
                0x5000,
                entry_of(&memory)
            ),
            Ok((3, 6))
        );
        assert_eq!(
            check_map(&handoff, BASE, REACH, 0x5000, entry_of(&memory)),
            Err(ProofError::NoMapEntry)
        );
    }

    #[test]
    fn a_missing_block_is_refused_first_middle_or_last() {
        for (table, index, physical) in [
            (0x3000, 0, 0),
            (0x3000, 2, 4 * MIB),
            (0x4000, 1, GIB + 2 * MIB),
        ] {
            assert_eq!(
                walk_changed(set(table, index, 0)),
                Err(ProofError::Missing(BASE + physical)),
                "{physical:#x}"
            );
        }
        // A whole directory missing.
        assert_eq!(
            walk_changed(set(0x2000, 1, 0)),
            Err(ProofError::Missing(BASE + GIB))
        );
    }

    #[test]
    fn a_missing_directory_reports_its_first_covered_block() {
        // Blocks 131 and 132 in gigabyte 1 start in bitmap word 2 at bit 3.
        let first = GIB + 131 * LARGE_PAGE_SIZE;
        let reach = first + 2 * LARGE_PAGE_SIZE;
        let bytes = structure(reach, &[(0, 0x800, 1), (first, 1024, 1)]);
        let handoff = Handoff::read(&bytes).unwrap();
        let mut memory = walked();
        set(0x2000, 1, 0)(&mut memory);
        assert_eq!(
            check_map(&handoff, BASE, reach, 0x1000, entry_of(&memory)),
            Err(ProofError::Missing(0xFFFF_8000_5060_0000))
        );
    }

    #[test]
    fn an_extra_block_is_refused_inside_the_reach_or_past_it() {
        // Reserved memory, a device, and nothing at all.
        for index in [4, 6, 100] {
            let physical = index as u64 * 2 * MIB;
            assert_eq!(
                walk_changed(set(0x3000, index, page(physical))),
                Err(ProofError::Extra(BASE + physical)),
                "{physical:#x}"
            );
        }
        // At the reach and the last entry of the reach's directory.
        for (index, physical) in [(2, REACH), (511, 2 * GIB - 2 * MIB)] {
            assert_eq!(
                walk_changed(set(0x4000, index, page(physical))),
                Err(ProofError::PastReach(BASE + physical))
            );
        }
        // A directory past the reach, including the final pointer slot.
        // Each walk starts fresh so the earlier slot cannot hide the last.
        for index in [5, 511] {
            assert_eq!(
                walk_changed(set(0x2000, index, 0x3000 | 0b11)),
                Err(ProofError::PastReach(BASE + index as u64 * GIB)),
                "directory-pointer slot {index}"
            );
        }
    }

    #[test]
    fn a_block_with_the_wrong_permissions_or_place_is_refused() {
        let at = BASE + 2 * MIB;
        let cases = [
            (page(2 * MIB) & !(1 << 63), ProofError::Executable(at)),
            (page(2 * MIB) & !0b10, ProofError::NotWritable(at)),
            (page(6 * MIB), ProofError::Elsewhere(at)),
            (page(0), ProofError::Elsewhere(at)),
            // The user bit, the global bit, the PAT bit, a reserved bit.
            (page(2 * MIB) | 1 << 2, ProofError::ExtraBits(at)),
            (page(2 * MIB) | 1 << 8, ProofError::ExtraBits(at)),
            (page(2 * MIB) | 1 << 12, ProofError::ExtraBits(at)),
            (page(2 * MIB) | 1 << 20, ProofError::ExtraBits(at)),
            // A 4 KiB table where a 2 MiB page should be.
            (0x9000 | 0b11, ProofError::NotLarge(at)),
        ];
        for (entry, error) in cases {
            assert_eq!(
                walk_changed(set(0x3000, 1, entry)),
                Err(error),
                "{entry:#x}"
            );
        }
    }

    #[test]
    fn an_upper_entry_must_reference_a_writable_table_and_nothing_else() {
        // A 1 GiB page.
        assert_eq!(
            walk_changed(set(0x2000, 1, GIB | 1 << 63 | 1 << 7 | 0b11)),
            Err(ProofError::NotLarge(BASE + GIB))
        );
        // Read-only, executable-disabled and global directory-pointer
        // entries.
        assert_eq!(
            walk_changed(set(0x2000, 1, 0x4000 | 0b01)),
            Err(ProofError::NotWritable(BASE + GIB))
        );
        for bit in [63, 8, 2] {
            assert_eq!(
                walk_changed(set(0x2000, 1, 0x4000 | 0b11 | 1 << bit)),
                Err(ProofError::ExtraBits(BASE + GIB)),
                "bit {bit}"
            );
        }
        // The top-level entry the same way.
        assert_eq!(
            walk_changed(set(0x1000, 256, 0x2000 | 0b01)),
            Err(ProofError::NotWritable(BASE))
        );
        assert_eq!(
            walk_changed(set(0x1000, 256, 0x2000 | 0b11 | 1 << 63)),
            Err(ProofError::ExtraBits(BASE))
        );
        assert_eq!(
            walk_changed(set(0x1000, 256, 1 << 7 | 0b11)),
            Err(ProofError::NotLarge(BASE))
        );
    }

    #[test]
    fn the_reach_must_be_the_end_of_the_covered_memory() {
        // Overstated by 2 MiB and by 1 GiB, with the hand-off saying so.
        for reach in [REACH + 2 * MIB, REACH + GIB] {
            assert_eq!(walk(&walked(), reach), Err(ProofError::ReachWrong(reach)));
        }
        // Understated, with the covered memory ending there too: the
        // block the map has past it is refused.
        let bytes = structure(GIB + 2 * MIB, &[(0, 0x800, 1), (GIB, 0x200, 3)]);
        let handoff = Handoff::read(&bytes).unwrap();
        assert_eq!(
            check_map(&handoff, BASE, GIB + 2 * MIB, 0x1000, entry_of(&walked())),
            Err(ProofError::PastReach(BASE + GIB + 2 * MIB))
        );
        // Understated, with the covered memory past it.
        let bytes = walked_handoff(REACH);
        let handoff = Handoff::read(&bytes).unwrap();
        assert_eq!(
            check_map(&handoff, BASE, GIB, 0x1000, entry_of(&walked())),
            Err(ProofError::ReachWrong(GIB))
        );
    }

    #[test]
    fn the_map_must_be_one_top_level_entry_from_its_start() {
        let bytes = walked_handoff(REACH);
        let handoff = Handoff::read(&bytes).unwrap();
        for (base, reach) in [
            (BASE + 2 * MIB, REACH),
            (BASE + GIB, REACH),
            (BASE, (1 << 39) + 2 * MIB),
        ] {
            assert_eq!(
                check_map(&handoff, base, reach, 0x1000, entry_of(&walked())),
                Err(ProofError::NotOneEntry(base)),
                "{base:#x} {reach:#x}"
            );
        }
    }

    #[test]
    fn a_table_outside_the_map_is_refused() {
        let memory = walked();
        let bytes = walked_handoff(REACH);
        let handoff = Handoff::read(&bytes).unwrap();
        assert_eq!(
            check_map(&handoff, BASE, REACH, 0x1000, |table, index| {
                (table != 0x4000).then(|| memory[&table][index as usize])
            }),
            Err(ProofError::OutsideMap(0x4000))
        );
    }

    #[test]
    fn the_covered_blocks_are_marked_one_gigabyte_at_a_time() {
        let bytes = structure(
            2 * GIB,
            &[
                (0, 1, 1),
                (4 * MIB - 4096, 1, 1),
                (6 * MIB, 0x200, 10),
                (GIB - 4096, 2, 2),
            ],
        );
        let handoff = Handoff::read(&bytes).unwrap();
        let low = covered(&handoff, 0);
        assert_eq!(low[0], 0b11);
        assert_eq!(low[1..7], [0; 6]);
        assert_eq!(low[7], 1 << 63);
        let high = covered(&handoff, GIB);
        assert_eq!(high, [1, 0, 0, 0, 0, 0, 0, 0]);
    }

    #[test]
    fn the_write_test_writes_reads_and_restores() {
        let frame = 0x7000;
        let memory = RefCell::new(
            (0..512)
                .map(|i| (frame + i * 8, i * 3))
                .collect::<BTreeMap<u64, u64>>(),
        );
        let writes = Cell::new(0);
        let result = write_test(
            frame,
            |at| memory.borrow()[&at],
            |at, value| {
                writes.set(writes.get() + 1);
                memory.borrow_mut().insert(at, value);
            },
        );
        assert_eq!(result, Ok(()));
        assert_eq!(writes.get(), 1024);
        assert!((0..512).all(|i| memory.borrow()[&(frame + i * 8)] == i * 3));
        // Each pattern differs from its neighbours'.
        assert_ne!(pattern(frame), pattern(frame + 8));
    }

    #[test]
    fn the_write_test_finds_writes_that_do_not_land_and_still_restores() {
        let frame = 0x7000;
        let words = |value: u64| {
            RefCell::new(
                (0..=512)
                    .map(|i| (frame + i * 8, value))
                    .collect::<BTreeMap<u64, u64>>(),
            )
        };
        // Writes to one word are lost: its pattern does not read back.
        let memory = words(7);
        let result = write_test(
            frame,
            |at| memory.borrow()[&at],
            |at, value| {
                if at != frame + 0x100 {
                    memory.borrow_mut().insert(at, value);
                }
            },
        );
        assert_eq!(result, Err(ProofError::Pattern(frame + 0x100)));
        assert!(memory.borrow().values().all(|&word| word == 7));
        // Writes landing eight bytes off.
        let memory = words(7);
        let result = write_test(
            frame,
            |at| memory.borrow()[&at],
            |at, value| {
                memory.borrow_mut().insert(at + 8, value);
            },
        );
        assert_eq!(result, Err(ProofError::Pattern(frame)));
        // Writes of what was there are lost: the old contents do not read
        // back.
        let memory = words(7);
        let result = write_test(
            frame,
            |at| memory.borrow()[&at],
            |at, value| {
                if value != 7 {
                    memory.borrow_mut().insert(at, value);
                }
            },
        );
        assert_eq!(result, Err(ProofError::Restore(frame)));
    }

    #[test]
    fn every_reason_reads_differently() {
        let errors = [
            ProofError::NoFreeFrame,
            ProofError::NotProcessors(0),
            ProofError::NotOneEntry(0),
            ProofError::ReachWrong(0),
            ProofError::CodeNotMapped(0),
            ProofError::CodeWrong(0),
            ProofError::NoMapEntry,
            ProofError::OutsideMap(0),
            ProofError::NotLarge(0),
            ProofError::Missing(0),
            ProofError::Extra(0),
            ProofError::PastReach(0),
            ProofError::Elsewhere(0),
            ProofError::NotWritable(0),
            ProofError::Executable(0),
            ProofError::ExtraBits(0),
            ProofError::Pattern(0),
            ProofError::Restore(0),
        ];
        let mut texts: Vec<_> = errors.map(|error| reason(error).0).to_vec();
        texts.sort();
        texts.dedup();
        assert_eq!(texts.len(), errors.len());
    }
}
