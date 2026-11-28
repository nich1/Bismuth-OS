//! The kernel's own proof of the map of physical memory, apart from the
//! reads and writes it makes: which free frame it writes to, which block
//! it can find that holds no memory, what its own code and the map must
//! translate to, the count of the map's tables and 2 MiB pages, and the
//! write test. `kernel/src/main.rs` makes the reads through `physical`.
//!
//! This file has no hardware code, so `xtask` also compiles it on the
//! development machine (with `#[path]`) and runs the tests at the bottom.
//! Entry layouts are the Intel SDM vol. 3A ch. 4, "4-Level Paging and
//! 5-Level Paging".

use bismuth_handoff::{Handoff, Kind};
use bismuth_paging::{LARGE_PAGE_SIZE, PAGE_SIZE, Permissions};

/// What the map allows: reading and writing, never running code.
pub const MAPPED: Permissions = Permissions {
    write: true,
    execute: false,
};

/// Present, bit 0 of every entry.
const PRESENT: u64 = 1;
/// Page size, bit 7 of a directory-pointer or directory entry.
const PAGE_SIZE_BIT: u64 = 1 << 7;
/// The address an entry points to: bits 51:12.
const ADDRESS: u64 = 0x000F_FFFF_FFFF_F000;

/// A way the map is not what the hand-off says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProofError {
    /// The hand-off lists no usable page other than page 0 to write to.
    NoFreeFrame,
    /// The kernel's code at this address is not mapped.
    CodeNotMapped(u64),
    /// The kernel's code reaches this physical address, which is not the
    /// kernel's memory, or may be written or not run.
    CodeWrong(u64),
    /// This address of the map does not reach its physical address,
    /// readable and writable, not executable.
    MapWrong(u64),
    /// This address, the map's base plus its reach, is mapped.
    PastReach(u64),
    /// The top-level entry the map's base lies under is not present.
    NoMapEntry,
    /// A table at this physical address is outside the map.
    OutsideMap(u64),
    /// The entry for this address of the map is not a 2 MiB page.
    NotLarge(u64),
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
        ProofError::CodeNotMapped(at) => ("the kernel's code is not mapped at", Some(at)),
        ProofError::CodeWrong(at) => ("the kernel's code is not its own memory at", Some(at)),
        ProofError::MapWrong(at) => ("the map does not lead to itself at", Some(at)),
        ProofError::PastReach(at) => ("the map reaches past its reach at", Some(at)),
        ProofError::NoMapEntry => ("no top-level entry for the map", None),
        ProofError::OutsideMap(at) => ("a table is outside the map at", Some(at)),
        ProofError::NotLarge(at) => ("not a 2 MiB page at", Some(at)),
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
/// covers touches, so the map leaves it out, if there is one.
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

/// Checks what `base + physical` translated to: `physical`, readable and
/// writable, not executable.
pub fn check_lookup(
    base: u64,
    physical: u64,
    found: Option<(u64, Permissions)>,
) -> Result<(), ProofError> {
    match found {
        Some(found) if found == (physical, MAPPED) => Ok(()),
        _ => Err(ProofError::MapWrong(base.wrapping_add(physical))),
    }
}

/// Counts the map's tables and 2 MiB pages under the top-level table at
/// physical address `root`, reading entries with `read` (the table's
/// physical address and the entry's index; `None` outside the map): the
/// directory-pointer table under the map's entry, each directory it points
/// to, and in each the entries, every one of which must be a 2 MiB page. A
/// 1 GiB page or a last-level table under the map is refused. Entry by
/// entry, so that no table is copied onto the kernel's small stack.
pub fn count(
    base: u64,
    root: u64,
    mut read: impl FnMut(u64, u64) -> Option<u64>,
) -> Result<(u64, u64), ProofError> {
    let mut entry =
        |table: u64, index: u64| read(table, index).ok_or(ProofError::OutsideMap(table));
    // A top-level entry covers 512 GiB: bits 47:39 index it.
    let top = entry(root, (base >> 39) & 0x1FF)?;
    if top & PRESENT == 0 {
        return Err(ProofError::NoMapEntry);
    }
    let (mut tables, mut blocks) = (1, 0);
    for gigabyte in 0..512 {
        let pointer = entry(top & ADDRESS, gigabyte)?;
        if pointer & PRESENT == 0 {
            continue;
        }
        let at = base.wrapping_add(gigabyte << 30);
        if pointer & PAGE_SIZE_BIT != 0 {
            return Err(ProofError::NotLarge(at));
        }
        tables += 1;
        for block in 0..512 {
            let page = entry(pointer & ADDRESS, block)?;
            if page & PRESENT == 0 {
                continue;
            }
            if page & PAGE_SIZE_BIT == 0 {
                return Err(ProofError::NotLarge(at.wrapping_add(block << 21)));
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
    // Put back what was there whatever happened.
    for (index, word) in (0u64..).zip(saved) {
        write(at(index), word);
    }
    for (index, word) in (0u64..).zip(saved) {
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
    fn the_map_must_lead_to_itself_readable_and_writable_only() {
        assert_eq!(check_lookup(BASE, 0x5000, Some((0x5000, MAPPED))), Ok(()));
        for found in [
            None,
            Some((0x6000, MAPPED)),
            Some((0x5000, CODE)),
            Some((
                0x5000,
                Permissions {
                    write: true,
                    execute: true,
                },
            )),
        ] {
            assert_eq!(
                check_lookup(BASE, 0x5000, found),
                Err(ProofError::MapWrong(BASE + 0x5000)),
                "{found:?}"
            );
        }
    }

    /// Tables as the boot stage builds them, by physical address: a
    /// top-level table at 0x1000 with entry 256, a directory-pointer table
    /// at 0x2000 with directories at 0x3000 (gigabyte 0) and 0x4000
    /// (gigabyte 4), holding `low` and `high` 2 MiB pages.
    fn tables(low: usize, high: usize) -> BTreeMap<u64, [u64; 512]> {
        let mut root = [0; 512];
        root[256] = 0x2000 | 0b11;
        let mut pointers = [0; 512];
        pointers[0] = 0x3000 | 0b11;
        pointers[4] = 0x4000 | 0b11;
        let mut low_directory = [0; 512];
        for (i, entry) in low_directory.iter_mut().take(low).enumerate() {
            *entry = (i as u64) << 21 | 1 << 63 | 1 << 7 | 0b11;
        }
        let mut high_directory = [0; 512];
        for (i, entry) in high_directory.iter_mut().take(high).enumerate() {
            *entry = ((4 << 30) + ((i as u64) << 21)) | 1 << 63 | 1 << 7 | 0b11;
        }
        BTreeMap::from([
            (0x1000, root),
            (0x2000, pointers),
            (0x3000, low_directory),
            (0x4000, high_directory),
        ])
    }

    /// An entry of `memory`'s tables, as `count` reads it.
    fn entry_of(memory: &BTreeMap<u64, [u64; 512]>) -> impl FnMut(u64, u64) -> Option<u64> + '_ {
        |table, index| memory.get(&table).map(|entries| entries[index as usize])
    }

    #[test]
    fn the_map_is_counted_table_by_table() {
        let mut memory = tables(128, 512);
        assert_eq!(count(BASE, 0x1000, entry_of(&memory)), Ok((3, 640)));
        // The entry the base lies under, not a fixed one.
        let mut moved = [0; 512];
        moved[300] = memory[&0x1000][256];
        memory.insert(0x5000, moved);
        assert_eq!(
            count(0xFFFF_9600_0000_0000, 0x5000, entry_of(&memory)),
            Ok((3, 640))
        );
        assert_eq!(
            count(BASE, 0x5000, entry_of(&memory)),
            Err(ProofError::NoMapEntry)
        );
    }

    #[test]
    fn the_count_refuses_what_the_boot_stage_never_builds() {
        // A table outside the map.
        let memory = tables(1, 1);
        assert_eq!(
            count(BASE, 0x1000, |table, index| {
                (table != 0x4000).then(|| memory[&table][index as usize])
            }),
            Err(ProofError::OutsideMap(0x4000))
        );
        // A 1 GiB page, and a last-level table, under the map.
        let mut memory = tables(4, 1);
        memory.get_mut(&0x2000).unwrap()[1] = 1 << 30 | 1 << 7 | 0b11;
        assert_eq!(
            count(BASE, 0x1000, entry_of(&memory)),
            Err(ProofError::NotLarge(BASE + (1 << 30)))
        );
        let mut memory = tables(4, 1);
        memory.get_mut(&0x3000).unwrap()[3] = 0x9000 | 0b11;
        assert_eq!(
            count(BASE, 0x1000, entry_of(&memory)),
            Err(ProofError::NotLarge(BASE + 3 * 2 * MIB))
        );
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
            ProofError::CodeNotMapped(0),
            ProofError::CodeWrong(0),
            ProofError::MapWrong(0),
            ProofError::PastReach(0),
            ProofError::NoMapEntry,
            ProofError::OutsideMap(0),
            ProofError::NotLarge(0),
            ProofError::Pattern(0),
            ProofError::Restore(0),
        ];
        let mut texts: Vec<_> = errors.map(|error| reason(error).0).to_vec();
        texts.sort();
        texts.dedup();
        assert_eq!(texts.len(), errors.len());
    }
}
