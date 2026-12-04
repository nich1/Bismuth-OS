//! Tests for the table builder. Tables are built in ordinary memory under
//! made-up physical addresses, then read back by [`walk`], which is written
//! separately from the library from the entry formats in the Intel SDM
//! volume 3A, chapter 4 "Paging", so a test failing means the library and
//! the manual disagree, not that two copies of the same code do.

// Building and walking test tables indexes and adds freely; the crate's lints
// are for the library itself.
#![allow(
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic
)]

use std::collections::{BTreeMap, BTreeSet};

use super::*;

/// The made-up physical address of the first test frame, which is the
/// top-level table. Its high bits are set so that an entry losing them shows.
const BASE: u64 = 0x000A_BCD0_0000_0000;
/// What a frame holds when it is handed out: present, writable, user and
/// page-size bits all set, so a table the library forgot to zero shows.
const GARBAGE: u64 = 0xDEAD_BEEF_DEAD_BEEF;

// Entry bits, from the SDM's 4-level paging entry-format tables.
const PRESENT: u64 = 1 << 0;
const WRITABLE: u64 = 1 << 1;
const NO_EXECUTE: u64 = 1 << 63;
const ADDRESS: u64 = 0x000F_FFFF_FFFF_F000;
/// Page size, bit 7 of a directory entry.
const PAGE_SIZE_BIT: u64 = 1 << 7;
/// The address of a 2 MiB page in a directory entry: bits 51:21.
const LARGE_ADDRESS: u64 = 0x000F_FFFF_FFE0_0000;

const PAGE: u64 = 0x1000;
const LARGE: u64 = 0x20_0000;
const READ: Permissions = Permissions {
    write: false,
    execute: false,
};
const READ_WRITE: Permissions = Permissions {
    write: true,
    execute: false,
};
const READ_EXECUTE: Permissions = Permissions {
    write: false,
    execute: true,
};
const ALL: Permissions = Permissions {
    write: true,
    execute: true,
};

/// Frames in a vector. Frame `n` has the physical address `BASE + n * 4 KiB`;
/// frame 0 is the top-level table, zeroed as the caller must provide it.
struct Memory {
    frames: Vec<[u64; 512]>,
    /// How many more frames `allocate_frame` may hand out.
    left: usize,
}

impl Memory {
    fn new(left: usize) -> Self {
        Memory {
            frames: vec![[0; 512]],
            left,
        }
    }

    fn root(&self) -> u64 {
        BASE
    }

    /// How many frames the library has taken.
    fn taken(&self) -> usize {
        self.frames.len() - 1
    }

    fn frame(&self, address: u64) -> &[u64; 512] {
        assert_eq!(address % PAGE, 0, "{address:#x} is not a frame");
        &self.frames[((address - BASE) / PAGE) as usize]
    }
}

impl PhysicalMemory for Memory {
    fn allocate_frame(&mut self) -> Option<u64> {
        if self.left == 0 {
            return None;
        }
        self.left -= 1;
        self.frames.push([GARBAGE; 512]);
        Some(BASE + self.taken() as u64 * PAGE)
    }

    fn table(&mut self, address: u64) -> &mut [u64; 512] {
        assert_eq!(address % PAGE, 0, "{address:#x} is not a frame");
        &mut self.frames[((address - BASE) / PAGE) as usize]
    }
}

/// Whether `address` is in the low or the high half of the 48-bit range.
fn canonical(address: u64) -> bool {
    !(0x0000_8000_0000_0000..0xFFFF_8000_0000_0000).contains(&address)
}

/// What the tables say about one virtual page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Found {
    Unmapped,
    Page(u64, Permissions),
}

/// Translates `address` by reading the tables the way the processor does,
/// and checks that every entry on the way holds only the bits it should.
///
/// The indices come from the page number by division, not by shifting and
/// masking as the library does.
fn walk(memory: &Memory, address: u64) -> Found {
    assert!(canonical(address), "{address:#x} cannot be walked");
    let page_number = (address % (1 << 48)) / PAGE;
    let indices = [
        page_number / (512 * 512 * 512),
        page_number / (512 * 512) % 512,
        page_number / 512 % 512,
        page_number % 512,
    ];
    let mut table = memory.root();
    for (level, index) in indices.into_iter().enumerate() {
        let entry = memory.frame(table)[index as usize];
        if entry & PRESENT == 0 {
            assert_eq!(
                entry, 0,
                "a non-present entry for {address:#x} is not empty"
            );
            return Found::Unmapped;
        }
        if level == 2 && entry & PAGE_SIZE_BIT != 0 {
            // A 2 MiB page (SDM vol. 3A ch. 4, the table "Format of a
            // Page-Directory Entry that Maps a 2-MByte Page"): present, the
            // page-size bit, maybe writable and no-execute, and nothing
            // else: bit 12 (PAT) and bits 20:13 (reserved) clear.
            assert_eq!(
                entry & !(LARGE_ADDRESS | WRITABLE | NO_EXECUTE),
                PRESENT | PAGE_SIZE_BIT,
                "2 MiB page entry {entry:#x} for {address:#x}"
            );
            let permissions = Permissions {
                write: entry & WRITABLE != 0,
                execute: entry & NO_EXECUTE == 0,
            };
            // The 4 KiB page inside it: the low 9 bits of the page number.
            let inside = page_number % 512 * PAGE;
            return Found::Page((entry & LARGE_ADDRESS) + inside, permissions);
        }
        if level < 3 {
            // Present and writable, with no no-execute, user or page-size bit.
            assert_eq!(
                entry & !ADDRESS,
                PRESENT | WRITABLE,
                "table entry {entry:#x} on the way to {address:#x}"
            );
            table = entry & ADDRESS;
        } else {
            // Present, maybe writable and no-execute, and either both
            // caching bits (write-through and cache-disable, bits 3 and 4)
            // or neither; never PAT (bit 7) or anything else.
            let caching = entry & 0b1_1000;
            assert!(
                caching == 0 || caching == 0b1_1000,
                "page entry {entry:#x} for {address:#x}"
            );
            assert_eq!(
                entry & !(ADDRESS | WRITABLE | NO_EXECUTE | caching),
                PRESENT,
                "page entry {entry:#x} for {address:#x}"
            );
            let permissions = Permissions {
                write: entry & WRITABLE != 0,
                execute: entry & NO_EXECUTE == 0,
            };
            return Found::Page(entry & ADDRESS, permissions);
        }
    }
    panic!("four levels always end in a page entry");
}

/// Maps `pages` pages and checks the result.
fn map_pages(
    memory: &mut Memory,
    virtual_start: u64,
    physical_start: u64,
    pages: u64,
    permissions: Permissions,
) {
    let root = memory.root();
    assert_eq!(
        map(
            memory,
            root,
            virtual_start,
            physical_start,
            pages * PAGE,
            permissions
        ),
        Ok(()),
        "mapping {virtual_start:#x}"
    );
}

/// Checks that the `pages` pages from `virtual_start` are mapped in order
/// from `physical_start`, and that the page on each side is not mapped.
fn assert_mapped(
    memory: &Memory,
    virtual_start: u64,
    physical_start: u64,
    pages: u64,
    permissions: Permissions,
) {
    for i in 0..pages {
        assert_eq!(
            walk(memory, virtual_start + i * PAGE),
            Found::Page(physical_start + i * PAGE, permissions),
            "page {i} from {virtual_start:#x}"
        );
    }
    for neighbour in [
        virtual_start.wrapping_sub(PAGE),
        virtual_start.wrapping_add(pages * PAGE),
    ] {
        if canonical(neighbour) {
            assert_eq!(walk(memory, neighbour), Found::Unmapped, "{neighbour:#x}");
        }
    }
}

/// Maps with the given arguments into fresh tables, expecting an error, and
/// checks that nothing was touched.
fn refused(virtual_start: u64, physical_start: u64, length: u64) -> Error {
    let mut memory = Memory::new(100);
    let root = memory.root();
    let result = map(
        &mut memory,
        root,
        virtual_start,
        physical_start,
        length,
        READ,
    );
    assert_eq!(memory.taken(), 0, "a refused mapping took frames");
    assert_eq!(
        memory.frames[0], [0; 512],
        "a refused mapping wrote an entry"
    );
    result.expect_err("the mapping is refused")
}

#[test]
fn maps_the_first_and_last_page_of_each_half() {
    for address in [
        0,
        0x0000_7FFF_FFFF_F000,
        0xFFFF_8000_0000_0000,
        0xFFFF_FFFF_FFFF_F000,
    ] {
        let mut memory = Memory::new(100);
        map_pages(&mut memory, address, 0x1234_5000, 1, READ_WRITE);
        assert_mapped(&memory, address, 0x1234_5000, 1, READ_WRITE);
        // One table at each level below the top.
        assert_eq!(memory.taken(), 3, "{address:#x}");
    }
}

#[test]
fn maps_a_range_crossing_a_table_boundary_at_each_level() {
    // The last page covered by one table and the first page of the next:
    // (start, tables needed below the top).
    let cases = [
        // Two last-level tables under one directory.
        (0x0000_0000_001F_F000, 4),
        // Two directories under one directory-pointer table.
        (0x0000_0000_3FFF_F000, 5),
        // Two directory-pointer tables under two top-level entries.
        (0x0000_007F_FFFF_F000, 6),
        // The same in the high half: top-level entries 510 and 511.
        (0xFFFF_FF7F_FFFF_F000, 6),
    ];
    for (start, tables) in cases {
        let mut memory = Memory::new(100);
        map_pages(&mut memory, start, 0x40_0000, 2, READ_EXECUTE);
        assert_mapped(&memory, start, 0x40_0000, 2, READ_EXECUTE);
        assert_eq!(memory.taken(), tables, "{start:#x}");
    }
}

#[test]
fn maps_the_kernel_at_its_base() {
    // Laid out like a kernel: code, read-only data, writable data.
    let base = 0xFFFF_FFFF_8000_0000;
    let mut memory = Memory::new(100);
    map_pages(&mut memory, base, 0x20_0000, 3, READ_EXECUTE);
    map_pages(&mut memory, base + 3 * PAGE, 0x20_3000, 2, READ);
    map_pages(&mut memory, base + 5 * PAGE, 0x30_0000, 1, READ_WRITE);
    for (page, expected) in [
        (0, Found::Page(0x20_0000, READ_EXECUTE)),
        (2, Found::Page(0x20_2000, READ_EXECUTE)),
        (3, Found::Page(0x20_3000, READ)),
        (4, Found::Page(0x20_4000, READ)),
        (5, Found::Page(0x30_0000, READ_WRITE)),
        (6, Found::Unmapped),
    ] {
        assert_eq!(walk(&memory, base + page * PAGE), expected, "page {page}");
    }
    assert_eq!(walk(&memory, base - PAGE), Found::Unmapped);
    // All three calls share one table at each level.
    assert_eq!(memory.taken(), 3);
}

#[test]
fn page_entries_carry_the_permissions() {
    let mut memory = Memory::new(100);
    for (i, permissions) in [READ, READ_WRITE, READ_EXECUTE, ALL]
        .into_iter()
        .enumerate()
    {
        let address = 0x10_0000 + i as u64 * PAGE;
        map_pages(
            &mut memory,
            address,
            0x9000_0000 + i as u64 * PAGE,
            1,
            permissions,
        );
    }
    // The bits themselves, as the processor reads them.
    let table = memory.frame(BASE + 3 * PAGE);
    assert_eq!(table[256], 0x9000_0000 | PRESENT | NO_EXECUTE);
    assert_eq!(table[257], 0x9000_1000 | PRESENT | WRITABLE | NO_EXECUTE);
    assert_eq!(table[258], 0x9000_2000 | PRESENT);
    assert_eq!(table[259], 0x9000_3000 | PRESENT | WRITABLE);
}

#[test]
fn existing_tables_are_reused() {
    let mut memory = Memory::new(100);
    map_pages(&mut memory, 0x5000, 0x1000, 1, READ);
    assert_eq!(memory.taken(), 3);
    // The next page: same tables.
    map_pages(&mut memory, 0x6000, 0x2000, 1, READ);
    assert_eq!(memory.taken(), 3);
    // The next 2 MiB: one new last-level table.
    map_pages(&mut memory, 0x20_0000, 0x3000, 1, READ);
    assert_eq!(memory.taken(), 4);
    assert_mapped(&memory, 0x5000, 0x1000, 2, READ);
    assert_mapped(&memory, 0x20_0000, 0x3000, 1, READ);
}

#[test]
fn new_tables_are_zeroed() {
    // Every frame starts full of set bits; after mapping one page each new
    // table must hold exactly one entry.
    let mut memory = Memory::new(100);
    map_pages(&mut memory, 0x0000_1234_5678_9000, 0x1000, 1, ALL);
    assert_eq!(memory.taken(), 3);
    for frame in &memory.frames {
        assert_eq!(frame.iter().filter(|&&entry| entry != 0).count(), 1);
    }
}

#[test]
fn maps_the_last_physical_page() {
    let last = (1 << 52) - PAGE;
    let mut memory = Memory::new(100);
    map_pages(&mut memory, 0x7000, last, 1, READ);
    assert_mapped(&memory, 0x7000, last, 1, READ);
}

#[test]
fn refuses_unaligned_arguments() {
    assert_eq!(refused(0x1800, 0x1000, PAGE), Error::Unaligned);
    assert_eq!(refused(0x1000, 0x1001, PAGE), Error::Unaligned);
    assert_eq!(refused(0x1000, 0x1000, PAGE + 1), Error::Unaligned);
}

#[test]
fn refuses_an_empty_range() {
    assert_eq!(refused(0x1000, 0x1000, 0), Error::Empty);
}

#[test]
fn refuses_non_canonical_addresses() {
    for address in [
        0x0000_8000_0000_0000,
        0xFFFF_7FFF_FFFF_F000,
        0x1234_0000_0000_0000,
        0x8000_0000_0000_0000,
    ] {
        assert_eq!(
            refused(address, 0, PAGE),
            Error::NonCanonical,
            "{address:#x}"
        );
    }
}

#[test]
fn refuses_ranges_that_leave_the_canonical_halves() {
    // Running off the top of the low half.
    assert_eq!(
        refused(0x0000_7FFF_FFFF_F000, 0, 2 * PAGE),
        Error::NonCanonical
    );
    // Running off the top of the high half, which wraps to 0.
    assert_eq!(
        refused(0xFFFF_FFFF_FFFF_F000, 0, 2 * PAGE),
        Error::NonCanonical
    );
    // Wrapping all the way round from the low half back into it: the last
    // byte would be 0xFFF, which is canonical and in the same half.
    assert_eq!(
        refused(0x2000, 0, 0xFFFF_FFFF_FFFF_F000),
        Error::NonCanonical
    );
    // Jumping the gap: both ends canonical, but in different halves.
    assert_eq!(refused(0, 0, 0xFFFF_8000_0000_1000), Error::NonCanonical);
}

#[test]
fn refuses_physical_addresses_beyond_52_bits() {
    assert_eq!(refused(0, 1 << 52, PAGE), Error::PhysicalTooLarge);
    assert_eq!(
        refused(0, (1 << 52) - PAGE, 2 * PAGE),
        Error::PhysicalTooLarge
    );
    // The end overflows 64 bits.
    assert_eq!(
        refused(0, 0xFFFF_FFFF_FFFF_F000, 2 * PAGE),
        Error::PhysicalTooLarge
    );
}

#[test]
fn refuses_a_mapped_page_and_keeps_the_pages_before_it() {
    let mut memory = Memory::new(100);
    map_pages(&mut memory, 0x3000, 0xA000, 1, READ);
    let root = memory.root();
    // Pages 0x1000 and 0x2000 are new, 0x3000 is taken, 0x4000 is never
    // reached.
    assert_eq!(
        map(&mut memory, root, 0x1000, 0x5_0000, 4 * PAGE, ALL),
        Err(Error::AlreadyMapped(0x3000))
    );
    assert_eq!(walk(&memory, 0x1000), Found::Page(0x5_0000, ALL));
    assert_eq!(walk(&memory, 0x2000), Found::Page(0x5_1000, ALL));
    assert_eq!(walk(&memory, 0x3000), Found::Page(0xA000, READ));
    assert_eq!(walk(&memory, 0x4000), Found::Unmapped);
}

#[test]
fn refuses_to_map_inside_a_large_page() {
    let mut memory = Memory::new(100);
    map_pages(&mut memory, 0x1F_F000, 0x1000, 1, READ);
    // Frames 1, 2 and 3 are the directory-pointer table, the directory and
    // the last-level table. Make the second 1 GiB a 1 GiB page and the second
    // 2 MiB a 2 MiB page (page-size bit 7).
    memory.frames[1][1] = 0x4000_0000 | 1 << 7 | WRITABLE | PRESENT;
    memory.frames[2][1] = 0x20_0000 | 1 << 7 | WRITABLE | PRESENT;
    let root = memory.root();
    assert_eq!(
        map(&mut memory, root, 0x4000_0000, 0, PAGE, READ),
        Err(Error::LargePage(0x4000_0000))
    );
    // The page before the 2 MiB page is free again after this, so the range
    // maps one page and stops at the large page.
    memory.frames[3][511] = 0;
    assert_eq!(
        map(&mut memory, root, 0x1F_F000, 0x7000, 2 * PAGE, READ),
        Err(Error::LargePage(0x20_0000))
    );
    assert_eq!(walk(&memory, 0x1F_F000), Found::Page(0x7000, READ));
    assert_eq!(memory.taken(), 3);
}

#[test]
fn stops_when_frames_run_out() {
    // Two frames: enough for the directory-pointer table and the directory,
    // which stay linked in, but not for the last-level table.
    let mut memory = Memory::new(2);
    let root = memory.root();
    assert_eq!(
        map(&mut memory, root, 0x1000, 0, PAGE, READ),
        Err(Error::OutOfFrames)
    );
    assert_eq!(memory.taken(), 2);
    assert_eq!(walk(&memory, 0x1000), Found::Unmapped);
    assert_eq!(memory.frames[2], [0; 512]);
    // One more frame maps the page, reusing the two tables.
    memory.left = 1;
    map_pages(&mut memory, 0x1000, 0, 1, READ);
    assert_eq!(memory.taken(), 3);
}

#[test]
fn running_out_part_way_keeps_the_pages_before() {
    // Three frames map the first page; the second needs a fourth.
    let mut memory = Memory::new(3);
    let root = memory.root();
    assert_eq!(
        map(&mut memory, root, 0x1F_F000, 0x8000, 2 * PAGE, READ),
        Err(Error::OutOfFrames)
    );
    assert_eq!(walk(&memory, 0x1F_F000), Found::Page(0x8000, READ));
    assert_eq!(walk(&memory, 0x20_0000), Found::Unmapped);
}

// ---------------------------------------------------------------------------
// 2 MiB pages.

/// Maps `blocks` 2 MiB pages and expects it to work.
fn map_blocks(
    memory: &mut Memory,
    virtual_start: u64,
    physical_start: u64,
    blocks: u64,
    permissions: Permissions,
) {
    let root = memory.root();
    assert_eq!(
        map_large(
            memory,
            root,
            virtual_start,
            physical_start,
            blocks * LARGE,
            permissions
        ),
        Ok(()),
        "mapping 2 MiB pages at {virtual_start:#x}"
    );
}

/// Maps 2 MiB pages with the given arguments into fresh tables, expecting
/// an error, and checks that nothing was touched.
fn refused_large(virtual_start: u64, physical_start: u64, length: u64) -> Error {
    let mut memory = Memory::new(100);
    let root = memory.root();
    let result = map_large(
        &mut memory,
        root,
        virtual_start,
        physical_start,
        length,
        READ_WRITE,
    );
    assert_eq!(memory.taken(), 0, "a refused mapping took frames");
    assert_eq!(
        memory.frames[0], [0; 512],
        "a refused mapping wrote an entry"
    );
    result.expect_err("the mapping is refused")
}

#[test]
fn large_page_entries_are_the_ones_worked_out_by_hand() {
    // Physical 5 GiB at the start of the kernel's half plus 5 GiB, as the
    // boot stage's map of physical memory puts it. Top-level index 256;
    // directory-pointer index 5 (5 GiB / 1 GiB); directory indices 0 and 1
    // (5 GiB is a multiple of 1 GiB, so the first 2 MiB of its gigabyte).
    let virtual_start = 0xFFFF_8001_4000_0000;
    for (permissions, flags) in [
        (READ, PRESENT | NO_EXECUTE),
        (READ_WRITE, PRESENT | WRITABLE | NO_EXECUTE),
        (READ_EXECUTE, PRESENT),
        (ALL, PRESENT | WRITABLE),
    ] {
        let mut memory = Memory::new(100);
        map_blocks(&mut memory, virtual_start, 0x1_4000_0000, 2, permissions);
        // A directory-pointer table and a directory, nothing more.
        assert_eq!(memory.taken(), 2);
        assert_eq!(memory.frames[0][256], (BASE + PAGE) | PRESENT | WRITABLE);
        assert_eq!(memory.frames[1][5], (BASE + 2 * PAGE) | PRESENT | WRITABLE);
        // Bit 7 is the page size; the address is bits 51:21.
        assert_eq!(memory.frames[2][0], 0x1_4000_0000 | 1 << 7 | flags);
        assert_eq!(memory.frames[2][1], 0x1_4020_0000 | 1 << 7 | flags);
        for frame in &memory.frames {
            assert_eq!(
                frame.iter().filter(|&&entry| entry != 0).count(),
                1 + usize::from(frame == &memory.frames[2])
            );
        }
        // Every 4 KiB inside them, by the separate walk, and nothing beside.
        assert_mapped(&memory, virtual_start, 0x1_4000_0000, 1024, permissions);
    }
}

#[test]
fn translates_inside_a_large_page() {
    let mut memory = Memory::new(100);
    let start = 0xFFFF_8000_0020_0000;
    map_blocks(&mut memory, start, 0x60_0000, 2, READ_WRITE);
    let root = memory.root();
    for (offset, physical) in [
        (0, 0x60_0000),
        (0x1F_FFFF, 0x7F_FFFF),
        (0x20_0000, 0x80_0000),
        (0x3F_FFFF, 0x9F_FFFF),
    ] {
        assert_eq!(
            translate(&mut memory, root, start + offset),
            Some((physical, READ_WRITE)),
            "{offset:#x}"
        );
    }
    assert_eq!(translate(&mut memory, root, start - 1), None);
    assert_eq!(translate(&mut memory, root, start + 0x40_0000), None);
}

#[test]
fn large_pages_cross_table_boundaries() {
    // The last 2 MiB of one gigabyte and the first of the next: two
    // directories. The last 2 MiB of the low half's first 512 GiB and the
    // first of the next: two directory-pointer tables too.
    for (start, tables) in [(0x3FE0_0000, 3), (0x7F_FFE0_0000, 4)] {
        let mut memory = Memory::new(100);
        map_blocks(&mut memory, start, 0x1000_0000, 2, READ);
        assert_eq!(memory.taken(), tables, "{start:#x}");
        assert_mapped(&memory, start, 0x1000_0000, 1024, READ);
    }
}

#[test]
fn maps_the_last_physical_large_page() {
    let last = (1 << 52) - LARGE;
    let mut memory = Memory::new(100);
    map_blocks(&mut memory, 0xFFFF_FFFF_FFE0_0000, last, 1, READ);
    assert_mapped(&memory, 0xFFFF_FFFF_FFE0_0000, last, 512, READ);
}

#[test]
fn large_pages_refuse_arguments_not_on_2_mib() {
    // Each on a 4 KiB page but not on 2 MiB, or a length of whole 4 KiB
    // pages that is not whole 2 MiB pages: refused, never rounded.
    assert_eq!(refused_large(0x1000, 0, LARGE), Error::Unaligned);
    assert_eq!(refused_large(0x10_0000, 0, LARGE), Error::Unaligned);
    assert_eq!(refused_large(0, 0x1000, LARGE), Error::Unaligned);
    assert_eq!(refused_large(0, 0x30_1000, LARGE), Error::Unaligned);
    assert_eq!(refused_large(0, 0, PAGE), Error::Unaligned);
    assert_eq!(refused_large(0, 0, LARGE + PAGE), Error::Unaligned);
    assert_eq!(refused_large(0x1, 0, LARGE), Error::Unaligned);
}

#[test]
fn large_pages_refuse_an_empty_range() {
    assert_eq!(refused_large(0, 0, 0), Error::Empty);
}

#[test]
fn large_pages_refuse_ranges_outside_the_canonical_halves() {
    assert_eq!(
        refused_large(0x0000_8000_0000_0000, 0, LARGE),
        Error::NonCanonical
    );
    assert_eq!(
        refused_large(0xFFFF_7FFF_FFE0_0000, 0, LARGE),
        Error::NonCanonical
    );
    // Off the top of the low half, and off the top of the high half.
    assert_eq!(
        refused_large(0x0000_7FFF_FFE0_0000, 0, 2 * LARGE),
        Error::NonCanonical
    );
    assert_eq!(
        refused_large(0xFFFF_FFFF_FFE0_0000, 0, 2 * LARGE),
        Error::NonCanonical
    );
    // Both ends canonical, in different halves.
    assert_eq!(
        refused_large(0, 0, 0xFFFF_8000_0020_0000),
        Error::NonCanonical
    );
}

#[test]
fn large_pages_refuse_physical_addresses_beyond_52_bits() {
    assert_eq!(refused_large(0, 1 << 52, LARGE), Error::PhysicalTooLarge);
    assert_eq!(
        refused_large(0, (1 << 52) - LARGE, 2 * LARGE),
        Error::PhysicalTooLarge
    );
    assert_eq!(
        refused_large(0, 0xFFFF_FFFF_FFE0_0000, 2 * LARGE),
        Error::PhysicalTooLarge
    );
}

#[test]
fn a_large_page_is_refused_over_a_present_directory_entry() {
    let mut memory = Memory::new(100);
    let root = memory.root();
    // A 4 KiB page in the second 2 MiB: its directory entry points to a
    // table, which holds nothing else.
    map_pages(&mut memory, 0x21_0000, 0x5000, 1, READ);
    assert_eq!(
        map_large(&mut memory, root, 0x20_0000, 0x80_0000, LARGE, READ),
        Err(Error::TableInTheWay(0x20_0000))
    );
    // The same with the table emptied: still a table.
    memory.frames[3][16] = 0;
    assert_eq!(
        map_large(&mut memory, root, 0x20_0000, 0x80_0000, LARGE, READ),
        Err(Error::TableInTheWay(0x20_0000))
    );
    // A 2 MiB page over a 2 MiB page.
    map_blocks(&mut memory, 0x60_0000, 0x80_0000, 1, READ);
    assert_eq!(
        map_large(&mut memory, root, 0x60_0000, 0xA0_0000, LARGE, ALL),
        Err(Error::AlreadyMapped(0x60_0000))
    );
    // A range from the first 2 MiB stops at the table: the first is mapped,
    // the third is left alone.
    assert_eq!(
        map_large(&mut memory, root, 0, 0xC0_0000, 3 * LARGE, READ_WRITE),
        Err(Error::TableInTheWay(0x20_0000))
    );
    assert_mapped(&memory, 0, 0xC0_0000, 512, READ_WRITE);
    assert_eq!(walk(&memory, 0x40_0000), Found::Unmapped);
    assert_eq!(walk(&memory, 0x60_0000), Found::Page(0x80_0000, READ));
    assert_eq!(memory.taken(), 3);
}

#[test]
fn a_large_page_is_refused_under_a_1_gib_page() {
    let mut memory = Memory::new(100);
    map_blocks(&mut memory, 0, 0, 1, READ);
    // Frame 1 is the directory-pointer table: make the second 1 GiB a page.
    memory.frames[1][1] = 0x4000_0000 | 1 << 7 | WRITABLE | PRESENT;
    let root = memory.root();
    assert_eq!(
        map_large(&mut memory, root, 0x4020_0000, 0, LARGE, READ),
        Err(Error::LargePage(0x4020_0000))
    );
    assert_eq!(memory.taken(), 2);
}

#[test]
fn a_4_kib_page_is_refused_inside_a_large_page() {
    let mut memory = Memory::new(100);
    map_blocks(&mut memory, 0x20_0000, 0x40_0000, 1, READ);
    let root = memory.root();
    for page in [0x20_0000, 0x21_0000, 0x3F_F000] {
        assert_eq!(
            map(&mut memory, root, page, 0x1000, PAGE, READ),
            Err(Error::LargePage(page))
        );
    }
    // No last-level table was made for it.
    assert_eq!(memory.taken(), 2);
}

#[test]
fn large_pages_stop_when_frames_run_out() {
    // One frame: the directory-pointer table, which stays linked in.
    let mut memory = Memory::new(1);
    let root = memory.root();
    assert_eq!(
        map_large(&mut memory, root, 0, 0, LARGE, READ),
        Err(Error::OutOfFrames)
    );
    assert_eq!(memory.taken(), 1);
    assert_eq!(memory.frames[1], [0; 512]);
    assert_eq!(walk(&memory, 0), Found::Unmapped);
    memory.left = 1;
    map_blocks(&mut memory, 0, 0, 1, READ);
    assert_eq!(memory.taken(), 2);
    // Part way: the second 2 MiB is in the next gigabyte and needs a
    // directory of its own.
    let mut memory = Memory::new(2);
    let root = memory.root();
    assert_eq!(
        map_large(&mut memory, root, 0x3FE0_0000, 0, 2 * LARGE, READ),
        Err(Error::OutOfFrames)
    );
    assert_eq!(walk(&memory, 0x3FE0_0000), Found::Page(0, READ));
    assert_eq!(walk(&memory, 0x4000_0000), Found::Unmapped);
}

/// A tiny xorshift generator (Marsaglia, 2003) so the randomised test is the
/// same on every run without a dependency.
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, limit: u64) -> u64 {
        self.next() % limit
    }
}

/// What the tables should hold, kept without any tables.
struct Model {
    /// Every mapped 4 KiB page, those inside 2 MiB pages among them.
    pages: BTreeMap<u64, (u64, Permissions)>,
    /// The tables below the top that exist, as (level, the address bits
    /// above the part that table covers).
    tables: BTreeSet<(u8, u64)>,
    /// The virtual address of every 2 MiB page.
    large: BTreeSet<u64>,
    /// Every 4 KiB page mapped uncached; the rest are write-back.
    uncached: BTreeSet<u64>,
    frames_left: u64,
}

/// Whether the range is canonical and in one half, in 128 bits where
/// nothing overflows.
fn model_canonical(start: u64, length: u64) -> bool {
    let last = u128::from(start) + u128::from(length) - 1;
    let canonical = |a: u128| {
        a < 0x0000_8000_0000_0000 || (0xFFFF_8000_0000_0000..=0xFFFF_FFFF_FFFF_FFFF).contains(&a)
    };
    let same_half = (u128::from(start) >= 0xFFFF_8000_0000_0000) == (last >= 0xFFFF_8000_0000_0000);
    canonical(u128::from(start)) && canonical(last) && same_half
}

impl Model {
    /// Takes the table at `level` for `low` (the address below bit 48) if
    /// it does not exist yet.
    fn table(&mut self, level: u8, low: u64) -> Result<(), Error> {
        let covers: u64 = match level {
            1 => 1 << 39,
            2 => 1 << 30,
            _ => 1 << 21,
        };
        if !self.tables.contains(&(level, low / covers)) {
            if self.frames_left == 0 {
                return Err(Error::OutOfFrames);
            }
            self.frames_left -= 1;
            self.tables.insert((level, low / covers));
        }
        Ok(())
    }

    /// Applies a 2 MiB mapping the way the library's documentation
    /// describes it, and returns what the library should return.
    fn map_large(
        &mut self,
        start: u64,
        physical: u64,
        length: u64,
        permissions: Permissions,
    ) -> Result<(), Error> {
        if !start.is_multiple_of(LARGE)
            || !physical.is_multiple_of(LARGE)
            || !length.is_multiple_of(LARGE)
        {
            return Err(Error::Unaligned);
        }
        if length == 0 {
            return Err(Error::Empty);
        }
        if !model_canonical(start, length) {
            return Err(Error::NonCanonical);
        }
        if u128::from(physical) + u128::from(length) > 1 << 52 {
            return Err(Error::PhysicalTooLarge);
        }
        for i in 0..length / LARGE {
            let block = start + i * LARGE;
            let low = block % (1 << 48);
            self.table(1, low)?;
            self.table(2, low)?;
            if self.large.contains(&block) {
                return Err(Error::AlreadyMapped(block));
            }
            if self.tables.contains(&(3, low / LARGE)) {
                return Err(Error::TableInTheWay(block));
            }
            self.large.insert(block);
            for page in 0..512 {
                self.pages.insert(
                    block + page * PAGE,
                    (physical + i * LARGE + page * PAGE, permissions),
                );
            }
        }
        Ok(())
    }

    /// Applies a mapping the way the library's documentation describes it,
    /// and returns what the library should return.
    fn map(
        &mut self,
        start: u64,
        physical: u64,
        length: u64,
        permissions: Permissions,
        caching: Caching,
    ) -> Result<(), Error> {
        if !start.is_multiple_of(PAGE)
            || !physical.is_multiple_of(PAGE)
            || !length.is_multiple_of(PAGE)
        {
            return Err(Error::Unaligned);
        }
        if length == 0 {
            return Err(Error::Empty);
        }
        if !model_canonical(start, length) {
            return Err(Error::NonCanonical);
        }
        if u128::from(physical) + u128::from(length) > 1 << 52 {
            return Err(Error::PhysicalTooLarge);
        }
        for i in 0..length / PAGE {
            let page = start + i * PAGE;
            // Inside a 2 MiB page the tables above it exist, so the walk
            // reaches its directory entry without taking frames.
            if self.large.contains(&(page & !(LARGE - 1))) {
                return Err(Error::LargePage(page));
            }
            if self.pages.contains_key(&page) {
                return Err(Error::AlreadyMapped(page));
            }
            let low = page % (1 << 48);
            for level in 1..=3 {
                self.table(level, low)?;
            }
            self.pages.insert(page, (physical + i * PAGE, permissions));
            if caching == Caching::Uncached {
                self.uncached.insert(page);
            }
        }
        Ok(())
    }

    fn expected(&self, page: u64) -> Found {
        match self.pages.get(&page) {
            Some(&(physical, permissions)) => Found::Page(physical, permissions),
            None => Found::Unmapped,
        }
    }

    /// What [`translate_caching`] must say about `page`'s caching: nothing
    /// if it is not mapped, else uncached if it was mapped so.
    fn expected_caching(&self, page: u64) -> Option<Option<Caching>> {
        self.pages.get(&page)?;
        Some(Some(if self.uncached.contains(&page) {
            Caching::Uncached
        } else {
            Caching::WriteBack
        }))
    }
}

/// Checks that [`translate_caching`] reports `page`'s caching as `model`
/// expects, and, for a 4 KiB page, that its entry's bits say the same.
fn assert_caching(memory: &mut Memory, model: &Model, page: u64) {
    let root = memory.root();
    let expected = model.expected_caching(page);
    assert_eq!(
        translate_caching(memory, root, page).map(|(_, _, caching)| caching),
        expected,
        "{page:#x}"
    );
    if expected.is_some() && !model.large.contains(&(page & !(LARGE - 1))) {
        assert_eq!(Some(walked_caching(memory, page)), expected, "{page:#x}");
    }
}

/// Maps many random ranges against [`Model`] and checks every result and
/// every page it covers with [`walk`].
#[test]
fn random_mappings_match_the_model() {
    // Starting points near the edges, so ranges collide, cross table
    // boundaries and run off the canonical halves.
    let bases: [u64; 11] = [
        0,
        0x0000_0000_001F_0000,
        0x0000_0000_3FFF_0000,
        0x0000_007F_FFFF_0000,
        0x0000_7FFF_FFFF_0000,
        0x0000_8000_0000_0000,
        0xFFFF_7FFF_FFFF_0000,
        0xFFFF_8000_0000_0000,
        0xFFFF_FF7F_FFFF_0000,
        0xFFFF_FFFF_8000_0000,
        0xFFFF_FFFF_FFFF_0000,
    ];
    let mut random = Random(0x5EED_0A6E_7AB1_E500);
    let mut outcomes: BTreeMap<&str, u32> = BTreeMap::new();
    for _ in 0..40 {
        let frames = 3 + random.below(40);
        let mut memory = Memory::new(frames as usize);
        let mut model = Model {
            pages: BTreeMap::new(),
            tables: BTreeSet::new(),
            large: BTreeSet::new(),
            uncached: BTreeSet::new(),
            frames_left: frames,
        };
        for _ in 0..100 {
            // One mapping in three is of 2 MiB pages, near the same edges,
            // so the two kinds meet in the same directories.
            if random.below(3) == 0 {
                let name = random_large(&mut random, &bases, &mut memory, &mut model);
                *outcomes.entry(name).or_default() += 1;
                continue;
            }
            let mut start = match random.below(8) {
                0 => random.next() & !0xFFF,
                _ => bases[random.below(bases.len() as u64) as usize]
                    .wrapping_add(random.below(32) * PAGE),
            };
            let mut length = match random.below(20) {
                0 => random.next() & !0xFFF,
                _ => random.below(9) * PAGE,
            };
            let mut physical = match random.below(10) {
                0 => random.next() & !0xFFF,
                1 => (1 << 52) - random.below(8) * PAGE,
                _ => random.below(1 << 40) * PAGE,
            };
            match random.below(40) {
                0 => start = start.wrapping_add(1 + random.below(0xFFF)),
                1 => length = length.wrapping_add(1 + random.below(0xFFF)),
                2 => physical = physical.wrapping_add(1 + random.below(0xFFF)),
                _ => {}
            }
            let permissions = Permissions {
                write: random.below(2) == 0,
                execute: random.below(2) == 0,
            };
            // One in three uncached, through `map_with_caching`; the rest
            // through `map` itself, which writes write-back.
            let caching = if random.below(3) == 0 {
                Caching::Uncached
            } else {
                Caching::WriteBack
            };

            let expected = model.map(start, physical, length, permissions, caching);
            let root = memory.root();
            let actual = match caching {
                Caching::WriteBack => map(&mut memory, root, start, physical, length, permissions),
                Caching::Uncached => map_with_caching(
                    &mut memory,
                    root,
                    start,
                    physical,
                    length,
                    permissions,
                    caching,
                ),
            };
            assert_eq!(
                actual, expected,
                "map({start:#x}, {physical:#x}, {length:#x}, {permissions:?}, {caching:?})"
            );
            if caching == Caching::Uncached {
                *outcomes.entry("uncached").or_default() += 1;
            }
            assert_eq!(memory.taken(), model.tables.len());
            *outcomes.entry(outcome(actual)).or_default() += 1;

            // The pages of the range and one on each side, where they can be
            // walked.
            if length <= 9 * PAGE {
                let first = (start & !0xFFF).wrapping_sub(PAGE);
                for i in 0..length / PAGE + 2 {
                    let page = first.wrapping_add(i * PAGE);
                    if canonical(page) {
                        assert_eq!(walk(&memory, page), model.expected(page), "{page:#x}");
                        assert_translates_as_walked(&mut memory, page);
                        assert_caching(&mut memory, &model, page);
                    }
                }
            }
        }
        for &page in model.pages.keys() {
            assert_eq!(walk(&memory, page), model.expected(page), "{page:#x}");
            assert_translates_as_walked(&mut memory, page);
            assert_caching(&mut memory, &model, page);
        }
        *outcomes.entry("uncached pages").or_default() += model.uncached.len() as u32;
    }
    // Every outcome of either kind of mapping must be common, or the test
    // explores too little: all but a table in the way, which only 2 MiB
    // pages meet, and a 1 GiB page on the way, which nothing writes.
    for name in [
        "mapped",
        "unaligned",
        "empty",
        "non-canonical",
        "physical too large",
        "already mapped",
        "large page",
        "out of frames",
        "large mapped",
        "large unaligned",
        "large empty",
        "large non-canonical",
        "large physical too large",
        "large already mapped",
        "large table in the way",
        "large out of frames",
        "uncached",
        "uncached pages",
    ] {
        let count = outcomes.get(name).copied().unwrap_or(0);
        assert!(count >= 20, "{name}: {outcomes:?}");
    }
}

/// The name of a result, for counting outcomes.
fn outcome(result: Result<(), Error>) -> &'static str {
    match result {
        Ok(()) => "mapped",
        Err(Error::Unaligned) => "unaligned",
        Err(Error::Empty) => "empty",
        Err(Error::NonCanonical) => "non-canonical",
        Err(Error::PhysicalTooLarge) => "physical too large",
        Err(Error::AlreadyMapped(_)) => "already mapped",
        Err(Error::LargePage(_)) => "large page",
        Err(Error::TableInTheWay(_)) => "table in the way",
        Err(Error::OutOfFrames) => "out of frames",
    }
}

/// One random 2 MiB mapping, against the model, with the first and last
/// page of every 2 MiB it covers and the pages on each side checked by
/// [`walk`]. Returns the outcome's name.
fn random_large(
    random: &mut Random,
    bases: &[u64],
    memory: &mut Memory,
    model: &mut Model,
) -> &'static str {
    let mut start = match random.below(8) {
        0 => random.next() & !(LARGE - 1),
        _ => (bases[random.below(bases.len() as u64) as usize] & !(LARGE - 1))
            .wrapping_add(random.below(4) * LARGE),
    };
    let mut length = match random.below(16) {
        0 => random.next() & !(LARGE - 1),
        _ => random.below(4) * LARGE,
    };
    let mut physical = match random.below(10) {
        0 => random.next() & !(LARGE - 1),
        1 => (1 << 52) - random.below(4) * LARGE,
        _ => random.below(1 << 31) * LARGE,
    };
    // Off 2 MiB, but often still on 4 KiB, which must be refused too.
    let off = |random: &mut Random| match random.below(2) {
        0 => (1 + random.below(511)) * PAGE,
        _ => 1 + random.below(LARGE - 1),
    };
    match random.below(16) {
        0 => start = start.wrapping_add(off(random)),
        1 => length = length.wrapping_add(off(random)),
        2 => physical = physical.wrapping_add(off(random)),
        _ => {}
    }
    let permissions = Permissions {
        write: random.below(2) == 0,
        execute: random.below(2) == 0,
    };
    let expected = model.map_large(start, physical, length, permissions);
    let root = memory.root();
    let actual = map_large(memory, root, start, physical, length, permissions);
    assert_eq!(
        actual, expected,
        "map_large({start:#x}, {physical:#x}, {length:#x}, {permissions:?})"
    );
    assert_eq!(memory.taken(), model.tables.len());
    if length <= 4 * LARGE && start.is_multiple_of(PAGE) && length.is_multiple_of(PAGE) {
        let mut pages = vec![start.wrapping_sub(PAGE), start.wrapping_add(length)];
        for i in 0..length / LARGE {
            let block = start.wrapping_add(i * LARGE);
            pages.extend([block, block.wrapping_add(LARGE - PAGE)]);
        }
        for page in pages {
            if canonical(page) {
                assert_eq!(walk(memory, page), model.expected(page), "{page:#x}");
                assert_translates_as_walked(memory, page);
            }
        }
    }
    match outcome(actual) {
        "mapped" => "large mapped",
        "unaligned" => "large unaligned",
        "empty" => "large empty",
        "non-canonical" => "large non-canonical",
        "physical too large" => "large physical too large",
        "already mapped" => "large already mapped",
        "large page" => "large under a large page",
        "table in the way" => "large table in the way",
        _ => "large out of frames",
    }
}

/// Checks that [`translate`] agrees with [`walk`] about `page`, at a byte
/// inside the page.
fn assert_translates_as_walked(memory: &mut Memory, page: u64) {
    let expected = match walk(memory, page) {
        Found::Unmapped => None,
        Found::Page(physical, permissions) => Some((physical + 0x123, permissions)),
    };
    let root = memory.root();
    assert_eq!(translate(memory, root, page + 0x123), expected, "{page:#x}");
}

/// An address whose four table indices all differ, mapped alone with `ALL`
/// to 0x9_8000, so frames 1, 2 and 3 are the tables below the top.
const LONE: u64 = 0x0000_1234_5678_9000;

/// The tables for [`LONE`] and the index of its entry in each, top first.
fn lone() -> (Memory, [(usize, usize); 4]) {
    let mut memory = Memory::new(3);
    map_pages(&mut memory, LONE, 0x9_8000, 1, ALL);
    let index = |shift: u32| ((LONE >> shift) & 0x1FF) as usize;
    let on_the_way = [
        (0, index(39)),
        (1, index(30)),
        (2, index(21)),
        (3, index(12)),
    ];
    (memory, on_the_way)
}

#[test]
fn translates_a_mapped_page_and_the_bytes_inside_it() {
    let (mut memory, _) = lone();
    let root = memory.root();
    for offset in [0, 1, 0xFFF] {
        assert_eq!(
            translate(&mut memory, root, LONE + offset),
            Some((0x9_8000 + offset, ALL))
        );
    }
    assert_eq!(translate(&mut memory, root, LONE + PAGE), None);
    assert_eq!(translate(&mut memory, root, LONE - 1), None);
}

#[test]
fn every_level_can_forbid_writes_or_running() {
    for level in 0..4 {
        let (mut memory, on_the_way) = lone();
        let (frame, index) = on_the_way[level];
        let root = memory.root();
        memory.frames[frame][index] &= !WRITABLE;
        assert_eq!(
            translate(&mut memory, root, LONE),
            Some((0x9_8000, READ_EXECUTE)),
            "read-only at level {level}"
        );
        memory.frames[frame][index] |= WRITABLE | NO_EXECUTE;
        assert_eq!(
            translate(&mut memory, root, LONE),
            Some((0x9_8000, READ_WRITE)),
            "no-execute at level {level}"
        );
        // Accessed, dirty, user and caching bits change nothing.
        memory.frames[frame][index] |= 0b111_1100;
        memory.frames[frame][index] &= !(1 << 7);
        assert_eq!(
            translate(&mut memory, root, LONE),
            Some((0x9_8000, READ_WRITE)),
            "other bits at level {level}"
        );
    }
}

#[test]
fn a_missing_entry_at_any_level_means_not_mapped() {
    for level in 0..4 {
        let (mut memory, on_the_way) = lone();
        let (frame, index) = on_the_way[level];
        let root = memory.root();
        memory.frames[frame][index] &= !PRESENT;
        assert_eq!(translate(&mut memory, root, LONE), None, "level {level}");
    }
}

#[test]
fn follows_large_pages_on_the_way() {
    let mut memory = Memory::new(100);
    map_pages(&mut memory, 0x1F_F000, 0x1000, 1, READ);
    let root = memory.root();
    // As in `refuses_to_map_inside_a_large_page`: frame 1 is the
    // directory-pointer table and frame 2 the directory. Bit 12 of a large
    // page entry is a caching bit, not part of the address.
    memory.frames[1][1] = 0x1_4000_0000 | 1 << 12 | 1 << 7 | WRITABLE | PRESENT;
    memory.frames[2][1] = 0x60_0000 | 1 << 12 | 1 << 7 | NO_EXECUTE | PRESENT;
    assert_eq!(
        translate(&mut memory, root, 0x4000_0000 + 0x1234_5678),
        Some((0x1_4000_0000 + 0x1234_5678, ALL))
    );
    assert_eq!(
        translate(&mut memory, root, 0x20_0000 + 0x1_2345),
        Some((0x60_0000 + 0x1_2345, READ))
    );
    // The page beside them is unchanged.
    assert_eq!(
        translate(&mut memory, root, 0x1F_F000),
        Some((0x1000, READ))
    );
    // A page-size bit in a top-level entry is reserved: not a 512 GiB page.
    memory.frames[0][1] = (BASE + PAGE) | 1 << 7 | WRITABLE | PRESENT;
    assert_eq!(translate(&mut memory, root, 1 << 39), None);
}

/// Page-level write-through and cache-disable, bits 3 and 4 of an entry
/// that maps a 4 KiB page (SDM vol. 3A ch. 4, the table "Format of a
/// Page-Table Entry that Maps a 4-KByte Page").
const PWT: u64 = 1 << 3;
const PCD: u64 = 1 << 4;
/// PAT, bit 7 of an entry that maps a 4 KiB page.
const PAT_4K: u64 = 1 << 7;
/// PAT, bit 12 of an entry that maps a 2 MiB page.
const PAT_2M: u64 = 1 << 12;

/// The raw entry that maps the 4 KiB page at `address`, found by division
/// as [`walk`] does, or `None` if a table on the way is missing.
fn page_entry(memory: &Memory, address: u64) -> Option<u64> {
    let page_number = (address % (1 << 48)) / PAGE;
    let indices = [
        page_number / (512 * 512 * 512),
        page_number / (512 * 512) % 512,
        page_number / 512 % 512,
        page_number % 512,
    ];
    let mut table = memory.root();
    for index in &indices[..3] {
        let entry = memory.frame(table)[*index as usize];
        if entry & PRESENT == 0 {
            return None;
        }
        table = entry & ADDRESS;
    }
    Some(memory.frame(table)[indices[3] as usize])
}

/// What the page entry at `address` says about caching, read from its
/// bits as the SDM gives them: PWT and PCD both clear, PAT clear, is
/// write-back; both set, PAT clear, uncached; anything else neither.
fn walked_caching(memory: &Memory, address: u64) -> Option<Caching> {
    let entry = page_entry(memory, address)?;
    match entry & (PWT | PCD | PAT_4K) {
        0 => Some(Caching::WriteBack),
        bits if bits == PWT | PCD => Some(Caching::Uncached),
        _ => None,
    }
}

#[test]
fn uncached_page_entries_are_the_ones_worked_out_by_hand() {
    let device = 0xFFFF_8080_0000_0000;
    let mut memory = Memory::new(100);
    let root = memory.root();
    assert_eq!(
        map_with_caching(
            &mut memory,
            root,
            device,
            0xFEE0_0000,
            PAGE,
            READ_WRITE,
            Caching::Uncached
        ),
        Ok(())
    );
    assert_eq!(
        map_with_caching(
            &mut memory,
            root,
            device + PAGE,
            0xFEC0_0000,
            PAGE,
            READ_EXECUTE,
            Caching::Uncached
        ),
        Ok(())
    );
    assert_eq!(
        map_with_caching(
            &mut memory,
            root,
            device + 2 * PAGE,
            0x1234_5000,
            PAGE,
            READ_WRITE,
            Caching::WriteBack
        ),
        Ok(())
    );
    // Frames 1, 2 and 3 are the directory-pointer table, the directory and
    // the last-level table; top-level entry 257, then index 0 below it.
    assert_eq!(memory.taken(), 3);
    assert_eq!(memory.frames[0][257], (BASE + PAGE) | PRESENT | WRITABLE);
    assert_eq!(memory.frames[1][0], (BASE + 2 * PAGE) | PRESENT | WRITABLE);
    assert_eq!(memory.frames[2][0], (BASE + 3 * PAGE) | PRESENT | WRITABLE);
    let table = memory.frame(BASE + 3 * PAGE);
    // Address, present, writable, write-through, cache-disable, no-execute.
    assert_eq!(table[0], 0x8000_0000_FEE0_001B);
    // Address, present, write-through, cache-disable: read and run.
    assert_eq!(table[1], 0x0000_0000_FEC0_0019);
    // Write-back is what `map` writes: no caching bit.
    assert_eq!(table[2], 0x8000_0000_1234_5003);
    assert_eq!(table[3..], [0; 509]);
    assert_eq!(walk(&memory, device), Found::Page(0xFEE0_0000, READ_WRITE));
    assert_eq!(walked_caching(&memory, device), Some(Caching::Uncached));
    assert_eq!(
        walked_caching(&memory, device + 2 * PAGE),
        Some(Caching::WriteBack)
    );
}

#[test]
fn map_writes_what_write_back_caching_writes() {
    let mut plain = Memory::new(100);
    let mut chosen = Memory::new(100);
    let root = plain.root();
    for (i, permissions) in [READ, READ_WRITE, READ_EXECUTE, ALL]
        .into_iter()
        .enumerate()
    {
        let address = 0x7000_0000 + i as u64 * 3 * PAGE;
        let physical = 0x9000_0000 + i as u64 * PAGE;
        let mapped = map(&mut plain, root, address, physical, 3 * PAGE, permissions);
        let with = map_with_caching(
            &mut chosen,
            root,
            address,
            physical,
            3 * PAGE,
            permissions,
            Caching::WriteBack,
        );
        assert_eq!((mapped, with), (Ok(()), Ok(())));
    }
    assert_eq!(plain.frames, chosen.frames);
}

#[test]
fn an_uncached_mapping_is_refused_as_map_refuses() {
    for (virtual_start, physical_start, length) in [
        (0x1001, 0x1000, PAGE),
        (0x1000, 0x1000, 0),
        (0x0000_7FFF_FFFF_F000, 0, 2 * PAGE),
        (0x0000_8000_0000_0000, 0, PAGE),
        (0x1000, (1 << 52) - PAGE, 2 * PAGE),
    ] {
        let mut memory = Memory::new(100);
        let root = memory.root();
        let result = map_with_caching(
            &mut memory,
            root,
            virtual_start,
            physical_start,
            length,
            READ_WRITE,
            Caching::Uncached,
        );
        assert_eq!(
            result,
            Err(refused(virtual_start, physical_start, length)),
            "{virtual_start:#x} {physical_start:#x} {length:#x}"
        );
        assert_eq!(memory.taken(), 0);
        assert_eq!(memory.frames[0], [0; 512]);
    }
    // A page already mapped, whatever caching it was mapped with.
    let mut memory = Memory::new(100);
    map_pages(&mut memory, 0x5000, 0x1000, 1, READ);
    let root = memory.root();
    assert_eq!(
        map_with_caching(
            &mut memory,
            root,
            0x4000,
            0x8000,
            2 * PAGE,
            READ,
            Caching::Uncached
        ),
        Err(Error::AlreadyMapped(0x5000))
    );
    // The page before it is mapped, uncached; the one refused is as it was.
    assert_eq!(walked_caching(&memory, 0x4000), Some(Caching::Uncached));
    assert_eq!(walked_caching(&memory, 0x5000), Some(Caching::WriteBack));
    assert_eq!(walk(&memory, 0x5000), Found::Page(0x1000, READ));
}

#[test]
fn translate_reports_a_pages_caching_and_ignores_it_for_the_rest() {
    let (mut memory, on_the_way) = lone();
    let root = memory.root();
    let (frame, index) = on_the_way[3];
    assert_eq!(
        translate_caching(&mut memory, root, LONE + 5),
        Some((0x9_8005, ALL, Some(Caching::WriteBack)))
    );
    // Each pattern of the three caching bits: only none and PWT with PCD
    // are choices the library writes; `translate` sees the same page
    // whatever they are.
    for (bits, caching) in [
        (0, Some(Caching::WriteBack)),
        (PWT | PCD, Some(Caching::Uncached)),
        (PWT, None),
        (PCD, None),
        (PAT_4K, None),
        (PAT_4K | PWT | PCD, None),
    ] {
        memory.frames[frame][index] = (memory.frames[frame][index] & !(PWT | PCD | PAT_4K)) | bits;
        assert_eq!(
            translate_caching(&mut memory, root, LONE + 5),
            Some((0x9_8005, ALL, caching)),
            "{bits:#x}"
        );
        assert_eq!(
            translate(&mut memory, root, LONE + 5),
            Some((0x9_8005, ALL)),
            "{bits:#x}"
        );
    }
    // Caching bits in an upper-level entry say how that level's table is
    // read, not the page: the page's own bits decide.
    memory.frames[frame][index] = (memory.frames[frame][index] & !(PWT | PCD | PAT_4K)) | PWT | PCD;
    for &(frame, index) in &on_the_way[..3] {
        memory.frames[frame][index] |= PWT | PCD;
    }
    assert_eq!(
        translate_caching(&mut memory, root, LONE),
        Some((0x9_8000, ALL, Some(Caching::Uncached)))
    );
    assert_eq!(translate_caching(&mut memory, root, LONE + PAGE), None);
}

#[test]
fn translate_reports_a_large_pages_caching_from_its_own_pat_bit() {
    let mut memory = Memory::new(100);
    let root = memory.root();
    assert_eq!(
        map_large(&mut memory, root, 0x4000_0000, 0x60_0000, LARGE, READ),
        Ok(())
    );
    assert_eq!(
        translate_caching(&mut memory, root, 0x4000_1234),
        Some((0x60_1234, READ, Some(Caching::WriteBack)))
    );
    // The directory is frame 2; bit 12 is PAT in a 2 MiB page's entry, bit
    // 7 its page size.
    memory.frames[2][0] |= PAT_2M;
    assert_eq!(
        translate_caching(&mut memory, root, 0x4000_1234),
        Some((0x60_1234, READ, None))
    );
    memory.frames[2][0] = (memory.frames[2][0] & !PAT_2M) | PWT | PCD;
    assert_eq!(
        translate_caching(&mut memory, root, 0x4000_1234),
        Some((0x60_1234, READ, Some(Caching::Uncached)))
    );
}

#[test]
fn non_canonical_addresses_are_not_mapped() {
    let mut memory = Memory::new(100);
    map_pages(&mut memory, 0, 0x1000, 1, READ);
    let root = memory.root();
    assert_eq!(translate(&mut memory, root, 0), Some((0x1000, READ)));
    // Bits 63:48 differ from bit 47, though the low bits index page 0.
    assert_eq!(translate(&mut memory, root, 0x0001_0000_0000_0000), None);
    assert_eq!(translate(&mut memory, root, 0xFFFF_0000_0000_0000), None);
}

#[test]
fn user_pages_are_lower_half_nonzero_and_never_writable_code() {
    let mut m = Memory::new(8);
    for (va, pa, p, why) in [
        (0, PAGE, READ, UserError::OutsideUser),
        (1 << 47, PAGE, READ, UserError::OutsideUser),
        (0xffff_8000_0000_0000, PAGE, READ, UserError::OutsideUser),
        (PAGE, PAGE, ALL, UserError::WritableCode),
        (PAGE + 1, PAGE, READ, UserError::Mapping(Error::Unaligned)),
        (PAGE, 1, READ, UserError::Mapping(Error::Unaligned)),
        (
            PAGE,
            1 << 52,
            READ,
            UserError::Mapping(Error::PhysicalTooLarge),
        ),
    ] {
        assert_eq!(map_user_page(&mut m, BASE, va, pa, p), Err(why));
        assert_eq!(m.taken(), 0);
    }
    for (va, pa, p) in [
        (PAGE, PAGE, READ),
        (2 * PAGE, 3 * PAGE, READ_WRITE),
        (3 * PAGE, 4 * PAGE, READ_EXECUTE),
        ((1 << 47) - PAGE, (1 << 52) - PAGE, READ_EXECUTE),
    ] {
        map_user_page(&mut m, BASE, va, pa, p).unwrap();
        assert_eq!(
            translate_access(&mut m, BASE, va + 37),
            Some((pa + 37, p, true))
        );
        assert_eq!(translate(&mut m, BASE, va + 37), Some((pa + 37, p)));
        let before = m.frames.clone();
        assert_eq!(
            map_user_page(&mut m, BASE, va, 0, READ),
            Err(UserError::Mapping(Error::AlreadyMapped(va)))
        );
        assert_eq!(m.frames, before);
    }
    assert_eq!(translate_access(&mut m, BASE, 0), None);
}

#[test]
fn every_level_restricts_user_access_and_no_parent_is_widened() {
    for level in 0..4 {
        for (clear, set, p) in [
            (4, 0, READ),
            (WRITABLE, 0, READ_WRITE),
            (0, NO_EXECUTE, READ_EXECUTE),
        ] {
            let (mut m, path) = lone();
            for (f, i) in path {
                m.frames[f][i] |= 4;
            }
            let (f, i) = path[level];
            m.frames[f][i] = (m.frames[f][i] & !clear) | set;
            let expected = Permissions {
                write: clear != WRITABLE,
                execute: set == 0,
            };
            assert_eq!(
                translate_access(&mut m, BASE, LONE),
                Some((0x9_8000, expected, clear != 4))
            );
            if level < 3 {
                let before = m.frames.clone();
                assert_eq!(
                    map_user_page(&mut m, BASE, LONE + PAGE, PAGE, p),
                    Err(UserError::RestrictedParent)
                );
                assert_eq!(m.frames, before);
                if clear != 4 {
                    map_user_page(&mut m, BASE, LONE + PAGE, PAGE, READ).unwrap();
                }
            }
        }
    }
}

#[test]
fn user_mapper_keeps_supervisor_and_large_pages_and_reports_exhaustion() {
    let mut m = Memory::new(6);
    map(&mut m, BASE, 0xffff_8000_0000_0000, PAGE, PAGE, READ).unwrap();
    let upper = m.frames[0][256..].to_vec();
    map_user_page(&mut m, BASE, PAGE, 0, READ).unwrap();
    assert_eq!(&m.frames[0][256..], upper);
    assert_eq!(
        translate_access(&mut m, BASE, 0xffff_8000_0000_0000),
        Some((PAGE, READ, false))
    );
    for left in 0..3 {
        let mut m = Memory::new(left);
        assert_eq!(
            map_user_page(&mut m, BASE, PAGE, 0, READ),
            Err(UserError::Mapping(Error::OutOfFrames))
        );
        assert_eq!(m.taken(), left);
        assert_eq!(translate_access(&mut m, BASE, PAGE), None);
    }
    for level in [1, 2] {
        let (mut m, path) = lone();
        for (f, i) in path {
            m.frames[f][i] |= 4;
        }
        let (f, i) = path[level];
        m.frames[f][i] = PRESENT | WRITABLE | 4 | PAGE_SIZE_BIT;
        let mask = if level == 1 { (1 << 30) - 1 } else { LARGE - 1 };
        assert_eq!(
            translate_access(&mut m, BASE, LONE),
            Some((LONE & mask, ALL, true))
        );
        let before = m.frames.clone();
        assert_eq!(
            map_user_page(&mut m, BASE, LONE, PAGE, READ),
            Err(UserError::Mapping(Error::LargePage(LONE)))
        );
        assert_eq!(m.frames, before);
        m.frames[f][i] &= !4;
        assert_eq!(
            translate_access(&mut m, BASE, LONE),
            Some((LONE & mask, ALL, false))
        );
    }
}
