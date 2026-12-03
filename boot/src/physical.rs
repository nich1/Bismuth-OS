//! The kernel's map of all physical memory: every 2 MiB block that holds
//! memory the firmware's memory map lists of a type the map covers
//! ([`mapped_type`]), at [`BASE`] plus its physical address, readable and
//! writable, never executable. Device registers, reserved, unusable,
//! persistent and unaccepted memory are left out, unless they share a
//! 2 MiB block with covered memory. Covered firmware runtime and ACPI NVS
//! memory, and left-out bytes in a covered block, must never be touched
//! through the map. `docs/boot.md`, "The map of physical memory", explains
//! it.
//!
//! How many tables it needs, from a memory map; building it with the table
//! builder; and checking what the tables in use hold, by other code than
//! built it. This file has no firmware or hardware code: the tables are
//! reached through [`PhysicalMemory`] and looked up through a function the
//! caller gives, so `xtask` also compiles it on the development machine
//! (with `#[path]`) and `cargo test --package xtask` runs the tests at the
//! bottom.
//!
//! Memory types are UEFI 2.10, section 7.2, `EFI_MEMORY_TYPE`; the table
//! layouts are the Intel SDM vol. 3A ch. 4, "4-Level Paging and 5-Level
//! Paging".

use bismuth_handoff::Kind;
use bismuth_paging::{self as paging, Error as PagingError, LARGE_PAGE_SIZE, Permissions};
use bismuth_paging::{PAGE_SIZE, PhysicalMemory};

use crate::leave;

/// Where physical address 0 appears: the first address of the top half,
/// which top-level entry [`TOP_ENTRY`] covers.
pub const BASE: u64 = 0xFFFF_8000_0000_0000;
/// The top-level entry the map lives under: 512 GiB of addresses.
pub const TOP_ENTRY: usize = 256;
/// How much physical memory one top-level entry can map: 512 GiB.
pub const LIMIT: u64 = 1 << 39;
/// What every page of the map allows: reading and writing, never running
/// code.
pub const MAPPED: Permissions = Permissions {
    write: true,
    execute: false,
};

// A top-level entry's index is bits 47:39 of the address, and bits 63:48
// repeat bit 47 (SDM vol. 3A ch. 4, "4-Level Paging and 5-Level Paging").
const _: () = assert!(BASE == 0xFFFF_0000_0000_0000 | (TOP_ENTRY as u64) << 39);
const _: () = assert!(TOP_ENTRY < 511, "entry 511 is the kernel's");

/// 1 GiB, what one directory covers.
const GIB: u64 = 1 << 30;

/// Why the map could not be built or does not hold what it should.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PhysicalFailure {
    /// The firmware's top-level table already uses entry [`TOP_ENTRY`].
    EntryUsed,
    /// Reading the memory map failed: the status, `None` if there was no
    /// service or the map was unusable.
    NoMap {
        /// The firmware's status, if it returned one.
        status: Option<usize>,
    },
    /// The memory map lists no memory to map.
    NoMemory,
    /// The descriptor starting here ends past [`LIMIT`].
    PastLimit {
        /// Its physical start.
        start: u64,
    },
    /// The memory map, read again after the tables' frames were taken,
    /// needs more tables than were taken.
    Grew {
        /// The tables taken.
        taken: u64,
        /// The tables it needs now.
        needed: u64,
    },
    /// The table builder refused the blocks starting at this physical
    /// address.
    Map {
        /// The first block's physical address.
        start: u64,
        /// What the builder returned.
        error: PagingError,
    },
    /// The map took another number of tables than it should.
    Tables {
        /// What the memory map needs.
        expected: u64,
        /// What was taken.
        taken: u64,
    },
    /// Looking up this address of the map in the tables in use found
    /// something other than the physical address it should reach, readable
    /// and writable, not executable.
    Walk {
        /// The address looked up.
        address: u64,
        /// The physical address and permissions found, if mapped.
        found: Option<(u64, Permissions)>,
        /// The physical address it should reach.
        expected: u64,
    },
    /// The 2 MiB at this address of the map is mapped but holds no memory
    /// the firmware lists, or lies past the reach.
    Extra {
        /// The block's address in the map.
        address: u64,
    },
    /// The kernel's pages read through the map sum differently from the
    /// pages as copied.
    Sum {
        /// The sum of the pages as copied.
        copied: u64,
        /// The sum read through the map.
        read: u64,
    },
    /// A kernel segment's pages cannot be read through the map as one
    /// block.
    ReadBack {
        /// The segment's number.
        segment: usize,
    },
}

/// What the memory map asks of the map.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Extent {
    /// The end of the last 2 MiB block that holds memory to map: the
    /// physical addresses the map covers start at 0 and end here.
    pub reach: u64,
    /// The tables it takes: one directory per gigabyte holding memory to
    /// map, and one directory-pointer table for them.
    pub tables: u64,
}

/// Whether memory of this firmware type goes in the map: the rule of the
/// hand-off library ([`Kind::in_physical_map`]) on the kind the type
/// becomes, so the map and the memory map the kernel gets cannot disagree.
/// That is types 1 to 7, 9 and 10 (UEFI 2.10, section 7.2): loader code and
/// data, boot-services code and data, runtime-services code and data,
/// conventional memory, ACPI reclaimable memory and ACPI NVS, covered by
/// the map though runtime-services and ACPI NVS memory must never be
/// touched. A descriptor
/// marked `EFI_MEMORY_SP` arrives here as reserved and is left out too.
pub fn mapped_type(firmware_type: u32) -> bool {
    Kind::from_firmware_type(firmware_type).in_physical_map()
}

/// The physical ranges to map: each descriptor of `map` (stepping by
/// `descriptor_size`, as [`leave::descriptors`] reads them) of a mapped
/// type with pages, as a start and an end (`None` when it does not fit in
/// 64 bits).
fn ranges(map: &[u8], descriptor_size: usize) -> impl Iterator<Item = (u64, Option<u64>)> + '_ {
    leave::descriptors(map, descriptor_size)
        .filter(|descriptor| descriptor.pages > 0 && mapped_type(descriptor.firmware_type))
        .map(|descriptor| {
            let end = descriptor
                .pages
                .checked_mul(PAGE_SIZE)
                .and_then(|length| descriptor.start.checked_add(length));
            (descriptor.start, end)
        })
}

/// What the memory map in `map` asks of the map, or why it cannot have
/// one: no memory to map, or memory past [`LIMIT`].
pub fn extent(map: &[u8], descriptor_size: usize) -> Result<Extent, PhysicalFailure> {
    // One bit per gigabyte of the 512.
    let mut gigabytes = [0u64; 8];
    let mut end_of_memory = 0;
    for (start, end) in ranges(map, descriptor_size) {
        let end = end
            .filter(|&end| end <= LIMIT)
            .ok_or(PhysicalFailure::PastLimit { start })?;
        // `start < end <= LIMIT`, so every gigabyte is below 512.
        for gigabyte in start / GIB..=(end - 1) / GIB {
            gigabytes[(gigabyte / 64) as usize] |= 1 << (gigabyte % 64);
        }
        end_of_memory = end_of_memory.max(end);
    }
    if end_of_memory == 0 {
        return Err(PhysicalFailure::NoMemory);
    }
    let touched: u32 = gigabytes.iter().map(|bits| bits.count_ones()).sum();
    Ok(Extent {
        // `LIMIT` is a multiple of 2 MiB, so this stays at or below it.
        reach: end_of_memory.next_multiple_of(LARGE_PAGE_SIZE),
        tables: 1 + u64::from(touched),
    })
}

/// Maps every 2 MiB block below `reach` that holds memory `map` lists, of a
/// mapped type, at [`BASE`] plus its address, under the top-level table at
/// `root`, with 2 MiB pages. Neighbouring blocks go to the table builder as
/// one range. Returns the number of blocks mapped.
pub fn build(
    memory: &mut impl PhysicalMemory,
    root: u64,
    map: &[u8],
    descriptor_size: usize,
    reach: u64,
) -> Result<u64, PhysicalFailure> {
    let holds_memory = |block: u64| {
        let block_end = block + LARGE_PAGE_SIZE;
        ranges(map, descriptor_size)
            .any(|(start, end)| start < block_end && end.is_none_or(|end| block < end))
    };
    let mut add = |start: u64, end: u64| {
        paging::map_large(memory, root, BASE + start, start, end - start, MAPPED)
            .map_err(|error| PhysicalFailure::Map { start, error })
    };
    let mut blocks = 0;
    let mut run = None;
    for block in (0..reach).step_by(LARGE_PAGE_SIZE as usize) {
        if holds_memory(block) {
            blocks += 1;
            run.get_or_insert(block);
        } else if let Some(start) = run.take() {
            add(start, block)?;
        }
    }
    if let Some(start) = run {
        add(start, reach)?;
    }
    Ok(blocks)
}

/// Checks the map against the memory map `map` with `look_up`, which looks
/// an address up in the tables in use the way the processor does, and the
/// number of tables the map took, `taken`, against `extent`. Returns the
/// number of 2 MiB blocks mapped.
///
/// Written apart from [`build`], descriptor by descriptor rather than block
/// by block: the first and last byte of every 2 MiB of every descriptor of a
/// mapped type must reach itself, readable and writable, not executable;
/// every 2 MiB below the reach that is mapped must be mapped the same way
/// and hold memory of some such descriptor; and every 2 MiB from the reach
/// to the end of its gigabyte must be missing. Beyond that gigabyte
/// nothing can be mapped without a directory of its own, and the tables
/// taken must be exactly one per gigabyte holding memory plus one.
pub fn check(
    map: &[u8],
    descriptor_size: usize,
    extent: Extent,
    taken: u64,
    mut look_up: impl FnMut(u64) -> Option<(u64, Permissions)>,
) -> Result<u64, PhysicalFailure> {
    // Check the policy independently so a change to the builder's MAPPED
    // cannot change what both passes accept.
    const REQUIRED: Permissions = Permissions {
        write: true,
        execute: false,
    };
    if taken != extent.tables {
        return Err(PhysicalFailure::Tables {
            expected: extent.tables,
            taken,
        });
    }
    let mut expect = |physical: u64| {
        let address = BASE + physical;
        let found = look_up(address);
        if found == Some((physical, REQUIRED)) {
            Ok(found)
        } else {
            Err(PhysicalFailure::Walk {
                address,
                found,
                expected: physical,
            })
        }
    };
    for descriptor in leave::descriptors(map, descriptor_size) {
        if descriptor.pages == 0 || !mapped_type(descriptor.firmware_type) {
            continue;
        }
        let end = descriptor
            .start
            .saturating_add(descriptor.pages.saturating_mul(PAGE_SIZE))
            .min(LIMIT);
        let mut block = descriptor.start - descriptor.start % LARGE_PAGE_SIZE;
        while block < end {
            expect(block)?;
            expect(block + LARGE_PAGE_SIZE - 1)?;
            block += LARGE_PAGE_SIZE;
        }
    }
    // The other direction, for what the memory map shows: every 2 MiB of a
    // descriptor that is left out, below `LIMIT`, must be missing unless a
    // mapped descriptor shares it.
    for descriptor in leave::descriptors(map, descriptor_size) {
        if descriptor.pages == 0 || mapped_type(descriptor.firmware_type) {
            continue;
        }
        let end = descriptor
            .start
            .saturating_add(descriptor.pages.saturating_mul(PAGE_SIZE))
            .min(LIMIT);
        let mut block = descriptor.start - descriptor.start % LARGE_PAGE_SIZE;
        while block < end {
            let shared = ranges(map, descriptor_size).any(|(start, other_end)| {
                start < block + LARGE_PAGE_SIZE && other_end.is_none_or(|e| block < e)
            });
            if !shared && look_up(BASE + block).is_some() {
                return Err(PhysicalFailure::Extra {
                    address: BASE + block,
                });
            }
            block += LARGE_PAGE_SIZE;
        }
    }
    let mut blocks = 0;
    let past_gigabyte = extent.reach.next_multiple_of(GIB);
    for block in (0..past_gigabyte).step_by(LARGE_PAGE_SIZE as usize) {
        let address = BASE + block;
        let Some(found) = look_up(address) else {
            continue;
        };
        // By block numbers: the descriptor's first and last byte's blocks
        // enclose this one.
        let held = leave::descriptors(map, descriptor_size).any(|descriptor| {
            let last = descriptor
                .start
                .saturating_add(descriptor.pages.saturating_mul(PAGE_SIZE))
                .saturating_sub(1);
            mapped_type(descriptor.firmware_type)
                && descriptor.pages > 0
                && descriptor.start / LARGE_PAGE_SIZE <= block / LARGE_PAGE_SIZE
                && last / LARGE_PAGE_SIZE >= block / LARGE_PAGE_SIZE
        });
        if block >= extent.reach || !held {
            return Err(PhysicalFailure::Extra { address });
        }
        if found != (block, REQUIRED) {
            return Err(PhysicalFailure::Walk {
                address,
                found: Some(found),
                expected: block,
            });
        }
        blocks += 1;
    }
    Ok(blocks)
}

/// Checks that the firmware's top-level table `entries` leaves entry
/// [`TOP_ENTRY`] empty (its present bit, bit 0, clear).
pub fn entry_free(entries: &[u64; 512]) -> Result<(), PhysicalFailure> {
    match entries.get(TOP_ENTRY) {
        Some(entry) if entry & 1 == 0 => Ok(()),
        _ => Err(PhysicalFailure::EntryUsed),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const STRIDE: usize = 48;
    const MIB: u64 = 1 << 20;
    const CONVENTIONAL: u32 = 7;
    const LOADER_DATA: u32 = 2;
    const BOOT_DATA: u32 = 4;
    const RESERVED: u32 = 0;
    const MMIO: u32 = 11;
    const MMIO_PORT: u32 = 12;

    /// A memory map of descriptors laid out as section 7.2 does, at the
    /// offsets written as numbers: type at 0, start at 8, pages at 24.
    fn memory_map(descriptors: &[(u32, u64, u64)]) -> Vec<u8> {
        let mut bytes = Vec::new();
        for &(kind, start, pages) in descriptors {
            let mut descriptor = vec![0; STRIDE];
            descriptor[0..4].copy_from_slice(&kind.to_le_bytes());
            descriptor[8..16].copy_from_slice(&start.to_le_bytes());
            descriptor[24..32].copy_from_slice(&pages.to_le_bytes());
            bytes.extend(descriptor);
        }
        bytes
    }

    /// Tables in a vector under made-up physical addresses: frame `n` at
    /// `FRAMES + n * 4 KiB`, frame 0 the top-level table.
    struct Tables {
        frames: Vec<[u64; 512]>,
    }

    const FRAMES: u64 = 0x7700_0000;

    impl Tables {
        fn new() -> Self {
            Tables {
                frames: vec![[0; 512]],
            }
        }
        fn taken(&self) -> u64 {
            self.frames.len() as u64 - 1
        }
        fn look_up(&mut self, address: u64) -> Option<(u64, Permissions)> {
            paging::translate(self, FRAMES, address)
        }
    }

    impl PhysicalMemory for Tables {
        fn allocate_frame(&mut self) -> Option<u64> {
            // Full of set bits, so a table the builder forgot to clear shows.
            self.frames.push([u64::MAX; 512]);
            Some(FRAMES + self.taken() * PAGE_SIZE)
        }
        fn table(&mut self, address: u64) -> &mut [u64; 512] {
            &mut self.frames[((address - FRAMES) / PAGE_SIZE) as usize]
        }
    }

    /// A map like QEMU's: memory in the first 256 MiB with a gap in the
    /// third 2 MiB, the reserved configuration window at 3.5 GiB, device
    /// registers just below 4 GiB, a gigabyte of memory at 4 GiB, and the
    /// reserved range at 1012 GiB, past 512 GiB.
    fn qemu_like() -> Vec<u8> {
        memory_map(&[
            (CONVENTIONAL, 0, 0xA0),
            (LOADER_DATA, MIB, 0x300),
            // 0x40_0000 to 0x60_0000 is not listed.
            (CONVENTIONAL, 6 * MIB, (250 * MIB) / PAGE_SIZE - 1),
            (BOOT_DATA, 256 * MIB - PAGE_SIZE, 1),
            (RESERVED, 0xE000_0000, 0x1_0000),
            (MMIO, 0xFFC0_0000, 0x400),
            (MMIO_PORT, 0xFEC0_0000, 1),
            (CONVENTIONAL, 4 * GIB, GIB / PAGE_SIZE),
            (RESERVED, 0xFD_0000_0000, 0x30_0000),
        ])
    }

    #[test]
    fn the_extent_counts_gigabytes_with_memory_and_skips_the_rest() {
        let map = qemu_like();
        // Up to the end of the memory at 4 GiB. Gigabytes 0 and 4 hold
        // memory; 3 only reserved memory and devices, and the reserved range
        // past 512 GiB is not memory either.
        assert_eq!(
            extent(&map, STRIDE),
            Ok(Extent {
                reach: 5 * GIB,
                tables: 3
            })
        );
        // A descriptor's end is rounded up to 2 MiB, and one that spans
        // gigabytes counts each.
        let map = memory_map(&[(CONVENTIONAL, GIB - PAGE_SIZE, 2)]);
        assert_eq!(
            extent(&map, STRIDE),
            Ok(Extent {
                reach: GIB + 2 * MIB,
                tables: 3
            })
        );
        // Empty descriptors count for nothing.
        let map = memory_map(&[(CONVENTIONAL, 0, 1), (CONVENTIONAL, 100 * GIB, 0)]);
        assert_eq!(
            extent(&map, STRIDE),
            Ok(Extent {
                reach: 2 * MIB,
                tables: 2
            })
        );
    }

    #[test]
    fn memory_up_to_512_gib_is_accepted_and_past_it_refused() {
        let last = LIMIT - PAGE_SIZE;
        let map = memory_map(&[(CONVENTIONAL, last, 1)]);
        assert_eq!(
            extent(&map, STRIDE),
            Ok(Extent {
                reach: LIMIT,
                tables: 2
            })
        );
        for (start, pages) in [(last, 2), (LIMIT, 1), (u64::MAX - 0xFFF, 1), (0, u64::MAX)] {
            let map = memory_map(&[(CONVENTIONAL, 0, 1), (BOOT_DATA, start, pages)]);
            assert_eq!(
                extent(&map, STRIDE),
                Err(PhysicalFailure::PastLimit { start }),
                "{start:#x} {pages:#x}"
            );
        }
        // What is left out may lie past it: device registers, and reserved
        // memory such as QEMU's range at 1012 GiB.
        for kind in [MMIO, RESERVED, 14, 15] {
            let map = memory_map(&[(CONVENTIONAL, 0, 1), (kind, 0xFD_0000_0000, 0x30_0000)]);
            assert!(extent(&map, STRIDE).is_ok(), "type {kind}");
        }
    }

    #[test]
    fn a_map_without_memory_is_refused() {
        assert_eq!(extent(&[], STRIDE), Err(PhysicalFailure::NoMemory));
        let map = memory_map(&[(MMIO, 0xFEC0_0000, 1), (CONVENTIONAL, 0x1000, 0)]);
        assert_eq!(extent(&map, STRIDE), Err(PhysicalFailure::NoMemory));
    }

    /// Builds the map of `map` in fresh tables and returns them, with the
    /// extent and the blocks mapped.
    fn built(map: &[u8]) -> (Tables, Extent, u64) {
        let extent = extent(map, STRIDE).expect("an extent");
        let mut tables = Tables::new();
        let blocks = build(&mut tables, FRAMES, map, STRIDE, extent.reach).expect("built");
        (tables, extent, blocks)
    }

    #[test]
    fn the_map_holds_each_block_with_memory_and_nothing_else() {
        let map = qemu_like();
        let (mut tables, extent, blocks) = built(&map);
        // 128 blocks in the first 256 MiB less the one not listed, and the
        // 512 of the gigabyte at 4 GiB.
        assert_eq!(blocks, 127 + 512);
        assert_eq!(tables.taken(), extent.tables);
        for (physical, mapped) in [
            (0, true),
            (0x1F_FFFF, true),
            (2 * MIB, true),
            (4 * MIB, false),
            (5 * MIB, false),
            (6 * MIB, true),
            (256 * MIB - 1, true),
            (256 * MIB, false),
            (0xE000_0000, false),
            (0xEFFF_FFFF, false),
            (0xFEC0_0000, false),
            (0xFFC0_0000, false),
            (4 * GIB, true),
            (5 * GIB - 1, true),
            (5 * GIB, false),
        ] {
            let expected = mapped.then_some((physical, MAPPED));
            assert_eq!(tables.look_up(BASE + physical), expected, "{physical:#x}");
        }
        // The entries themselves (SDM vol. 3A ch. 4): top-level entry 256
        // to the directory-pointer table, its entries 0 and 4 to
        // directories, and the first directory's entry 0 a 2 MiB page:
        // present, writable, bit 7, no-execute bit 63, address 0.
        assert_eq!(tables.frames[0][256], (FRAMES + PAGE_SIZE) | 0b11);
        assert_eq!(tables.frames[1][0], (FRAMES + 2 * PAGE_SIZE) | 0b11);
        assert_eq!(tables.frames[1][1..4], [0; 3]);
        assert_eq!(tables.frames[1][4], (FRAMES + 3 * PAGE_SIZE) | 0b11);
        assert_eq!(tables.frames[3][0], (4 * GIB) | 1 << 63 | 1 << 7 | 0b11);
        assert_eq!(tables.frames[2][0], 1 << 63 | 1 << 7 | 0b11);
        assert_eq!(tables.frames[2][2], 0);
        assert_eq!(tables.frames[2][3], 0x60_0000 | 1 << 63 | 1 << 7 | 0b11);
        // Only entry 256 at the top.
        assert_eq!(tables.frames[0].iter().filter(|&&e| e != 0).count(), 1);
        // And the separate check agrees.
        let checked = check(&map, STRIDE, extent, tables.taken(), |a| tables.look_up(a));
        assert_eq!(checked, Ok(blocks));
    }

    #[test]
    fn blocks_shared_by_descriptors_are_mapped_once() {
        // Three descriptors in one 2 MiB, and one across two.
        let map = memory_map(&[
            (CONVENTIONAL, 0, 1),
            (BOOT_DATA, PAGE_SIZE, 1),
            (LOADER_DATA, 2 * PAGE_SIZE, 4),
            (CONVENTIONAL, 3 * MIB, 512),
        ]);
        let (mut tables, extent, blocks) = built(&map);
        assert_eq!(extent.reach, 6 * MIB);
        assert_eq!(blocks, 3);
        assert_eq!(
            check(&map, STRIDE, extent, tables.taken(), |a| tables.look_up(a)),
            Ok(3)
        );
    }

    #[test]
    fn both_passes_check_permissions_at_the_mapped_block() {
        let block = 4 * MIB;
        let map = memory_map(&[(CONVENTIONAL, block, 1)]);
        let (mut tables, extent, blocks) = built(&map);
        let taken = tables.taken();
        assert_eq!(blocks, 1);
        assert_eq!(
            check(&map, STRIDE, extent, taken, |a| tables.look_up(a)),
            Ok(1)
        );

        // The descriptor walk visits the block start first, the sweep second.
        // Change just one answer so the other pass cannot mask a missed check.
        for visit in [1, 2] {
            for permissions in [
                Permissions {
                    write: false,
                    execute: false,
                },
                Permissions {
                    write: true,
                    execute: true,
                },
            ] {
                let mut visits = 0;
                let result = check(&map, STRIDE, extent, taken, |address| {
                    if address == BASE + block {
                        visits += 1;
                        if visits == visit {
                            return Some((block, permissions));
                        }
                    }
                    tables.look_up(address)
                });
                assert_eq!(visits, visit);
                assert_eq!(
                    result,
                    Err(PhysicalFailure::Walk {
                        address: BASE + block,
                        found: Some((block, permissions)),
                        expected: block,
                    })
                );
            }
        }
    }

    #[test]
    fn the_check_finds_each_kind_of_wrong_map() {
        let map = qemu_like();
        let check_now = |tables: &mut Tables, extent: Extent| {
            let taken = tables.taken();
            check(&map, STRIDE, extent, taken, |a| tables.look_up(a))
        };
        // A block missing: the last 2 MiB of the memory at 4 GiB, whose
        // directory is frame 3.
        let (mut tables, extent, _) = built(&map);
        tables.frames[3][511] = 0;
        assert_eq!(
            check_now(&mut tables, extent),
            Err(PhysicalFailure::Walk {
                address: BASE + 5 * GIB - 2 * MIB,
                found: None,
                expected: 5 * GIB - 2 * MIB
            })
        );
        // A block of the reserved window at 3.5 GiB mapped, in a directory
        // of its own, with the count of tables put right so that only the
        // look at the left-out descriptors can find it.
        let (mut tables, extent, _) = built(&map);
        paging::map_large(
            &mut tables,
            FRAMES,
            BASE + 0xE000_0000,
            0xE000_0000,
            LARGE_PAGE_SIZE,
            MAPPED,
        )
        .expect("a block of reserved memory");
        let taken = tables.taken();
        let counted = Extent {
            tables: taken,
            ..extent
        };
        assert_eq!(
            check(&map, STRIDE, counted, taken, |a| tables.look_up(a)),
            Err(PhysicalFailure::Extra {
                address: BASE + 0xE000_0000
            })
        );
        // A block at the wrong frame.
        let (mut tables, extent, _) = built(&map);
        tables.frames[2][0] += LARGE_PAGE_SIZE;
        assert!(matches!(
            check_now(&mut tables, extent),
            Err(PhysicalFailure::Walk { address: BASE, .. })
        ));
        // Read-only, or executable.
        for bit in [1 << 1, 1 << 63] {
            let (mut tables, extent, _) = built(&map);
            tables.frames[2][5] ^= bit;
            assert!(matches!(
                check_now(&mut tables, extent),
                Err(PhysicalFailure::Walk { .. })
            ));
        }
        // An extra block where nothing is listed, inside the reach.
        let (mut tables, extent, _) = built(&map);
        paging::map_large(
            &mut tables,
            FRAMES,
            BASE + 4 * MIB,
            4 * MIB,
            LARGE_PAGE_SIZE,
            MAPPED,
        )
        .expect("an extra block");
        assert_eq!(
            check_now(&mut tables, extent),
            Err(PhysicalFailure::Extra {
                address: BASE + 4 * MIB
            })
        );
        // A table more than the memory map needs.
        let (mut tables, extent, _) = built(&map);
        tables.allocate_frame();
        assert_eq!(
            check_now(&mut tables, extent),
            Err(PhysicalFailure::Tables {
                expected: 3,
                taken: 4
            })
        );
    }

    #[test]
    fn the_last_byte_of_each_block_is_looked_up_too() {
        // The second 2 MiB made of 4 KiB pages, all right but the last one,
        // with the count of tables put right, so only the look at the last
        // byte finds it.
        let map = memory_map(&[(CONVENTIONAL, 0, 1024)]);
        let (mut tables, extent, _) = built(&map);
        tables.frames[2][1] = 0;
        let pages = (LARGE_PAGE_SIZE - PAGE_SIZE) / PAGE_SIZE;
        paging::map(
            &mut tables,
            FRAMES,
            BASE + 2 * MIB,
            2 * MIB,
            pages * PAGE_SIZE,
            MAPPED,
        )
        .unwrap();
        let last = 4 * MIB - PAGE_SIZE;
        paging::map(&mut tables, FRAMES, BASE + last, 0, PAGE_SIZE, MAPPED).unwrap();
        let taken = tables.taken();
        let counted = Extent {
            tables: taken,
            ..extent
        };
        assert_eq!(
            check(&map, STRIDE, counted, taken, |a| tables.look_up(a)),
            Err(PhysicalFailure::Walk {
                address: BASE + 4 * MIB - 1,
                found: Some((PAGE_SIZE - 1, MAPPED)),
                expected: 4 * MIB - 1
            })
        );
    }

    #[test]
    fn a_mapped_block_at_or_past_a_reach_given_too_short_is_refused() {
        // Built for a reach of 4 MiB, checked against one of 2 MiB.
        let map = memory_map(&[(CONVENTIONAL, 0, 1024)]);
        let (mut tables, extent, _) = built(&map);
        let short = Extent {
            reach: 2 * MIB,
            ..extent
        };
        let taken = tables.taken();
        assert_eq!(
            check(&map, STRIDE, short, taken, |a| tables.look_up(a)),
            Err(PhysicalFailure::Extra {
                address: BASE + 2 * MIB
            })
        );
    }

    #[test]
    fn a_block_past_the_reach_is_found_up_to_the_end_of_its_gigabyte() {
        // Memory in the first 2 MiB only; a block mapped at 4 MiB and one
        // at the last 2 MiB of the gigabyte, each without its descriptor.
        let map = memory_map(&[(CONVENTIONAL, 0, 1)]);
        for at in [4 * MIB, GIB - 2 * MIB] {
            let (mut tables, extent, _) = built(&map);
            assert_eq!(extent.reach, 2 * MIB);
            paging::map_large(&mut tables, FRAMES, BASE + at, at, LARGE_PAGE_SIZE, MAPPED)
                .expect("an extra block");
            let taken = tables.taken();
            assert_eq!(
                check(&map, STRIDE, extent, taken, |a| tables.look_up(a)),
                Err(PhysicalFailure::Extra { address: BASE + at }),
                "{at:#x}"
            );
        }
        // Reserved memory in the next gigabyte, mapped there with the count
        // of tables put right: past the reach's gigabyte, only the look at
        // the left-out descriptors finds it.
        let reserved = memory_map(&[(CONVENTIONAL, 0, 1), (RESERVED, GIB, 512)]);
        let (mut tables, extent, _) = built(&reserved);
        paging::map_large(
            &mut tables,
            FRAMES,
            BASE + GIB,
            GIB,
            LARGE_PAGE_SIZE,
            MAPPED,
        )
        .expect("a block of reserved memory");
        let taken = tables.taken();
        let counted = Extent {
            tables: taken,
            ..extent
        };
        assert_eq!(
            check(&reserved, STRIDE, counted, taken, |a| tables.look_up(a)),
            Err(PhysicalFailure::Extra {
                address: BASE + GIB
            })
        );
        // In the next gigabyte it needs a directory more, which the count
        // of tables finds.
        let (mut tables, extent, _) = built(&map);
        paging::map_large(
            &mut tables,
            FRAMES,
            BASE + GIB,
            GIB,
            LARGE_PAGE_SIZE,
            MAPPED,
        )
        .expect("an extra block");
        let taken = tables.taken();
        assert_eq!(
            check(&map, STRIDE, extent, taken, |a| tables.look_up(a)),
            Err(PhysicalFailure::Tables {
                expected: 2,
                taken: 3
            })
        );
    }

    #[test]
    fn only_memory_the_kernel_may_use_is_mapped() {
        // Reserved, unusable, device registers of both kinds, PAL code,
        // persistent and unaccepted memory, and a type for operating system
        // loaders, each in a 2 MiB of its own above the first.
        let left_out = [RESERVED, 8, MMIO, MMIO_PORT, 13, 14, 15, 0x8000_0000];
        let mut descriptors = vec![(CONVENTIONAL, 0, 1)];
        for (i, &kind) in left_out.iter().enumerate() {
            descriptors.push((kind, (i as u64 + 1) * 2 * MIB, 512));
        }
        // And a block of memory after them, so they lie inside the reach.
        descriptors.push((CONVENTIONAL, 20 * MIB, 1));
        let map = memory_map(&descriptors);
        let (mut tables, extent, blocks) = built(&map);
        assert_eq!((extent.reach, blocks), (22 * MIB, 2));
        for i in 1..=left_out.len() as u64 {
            assert_eq!(tables.look_up(BASE + i * 2 * MIB), None, "block {i}");
        }
        let taken = tables.taken();
        assert_eq!(
            check(&map, STRIDE, extent, taken, |a| tables.look_up(a)),
            Ok(2)
        );
        // Exactly UEFI types 1 to 7, 9 and 10.
        for kind in 0..=0x100 {
            assert_eq!(
                mapped_type(kind),
                matches!(kind, 1..=7 | 9 | 10),
                "type {kind}"
            );
        }
    }

    #[test]
    fn a_used_top_level_entry_is_refused() {
        let mut entries = [0; 512];
        assert_eq!(entry_free(&entries), Ok(()));
        entries[255] = 0x1003;
        entries[257] = 0x2003;
        // Not present: free.
        entries[256] = 0x5000;
        assert_eq!(entry_free(&entries), Ok(()));
        entries[256] = 0x5001;
        assert_eq!(entry_free(&entries), Err(PhysicalFailure::EntryUsed));
    }

    #[test]
    fn the_builder_refusing_is_reported_with_where() {
        let map = memory_map(&[(CONVENTIONAL, 0, 1)]);
        let mut tables = Tables::new();
        // A table already where the first block goes.
        paging::map(&mut tables, FRAMES, BASE + PAGE_SIZE, 0, PAGE_SIZE, MAPPED).unwrap();
        assert_eq!(
            build(&mut tables, FRAMES, &map, STRIDE, 2 * MIB),
            Err(PhysicalFailure::Map {
                start: 0,
                error: PagingError::TableInTheWay(BASE)
            })
        );
    }
}
