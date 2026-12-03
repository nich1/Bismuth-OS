//! Tests for the hand-off structure. Structures for the reader are written
//! byte by byte from the layout in `docs/handoff.md` by [`encode`], not by
//! the builder, so a test failing means the code and the documented layout
//! disagree, not that two copies of the same code do.

// Building test inputs indexes and adds freely; the crate's lints are for the
// library itself.
#![allow(
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic
)]

use super::*;
use std::collections::BTreeMap;

const PAGE: u64 = PAGE_SIZE;

// UEFI 2.10, section 7.2, `EFI_MEMORY_TYPE`: the values the tests use by name.
const RESERVED_TYPE: u32 = 0;
const LOADER_CODE: u32 = 1;
const LOADER_DATA: u32 = 2;
const BOOT_CODE: u32 = 3;
const BOOT_DATA: u32 = 4;
const CONVENTIONAL: u32 = 7;
const ACPI_RECLAIM: u32 = 9;

/// A region by page numbers rather than addresses.
fn at(first_page: u64, pages: u64, kind: Kind) -> Region {
    Region {
        start: first_page * PAGE,
        pages,
        kind,
    }
}

fn put(bytes: &mut [u8], at: usize, value: &[u8]) {
    bytes[at..at + value.len()].copy_from_slice(value);
}
fn put16(bytes: &mut [u8], at: usize, value: u16) {
    put(bytes, at, &value.to_le_bytes());
}
fn put32(bytes: &mut [u8], at: usize, value: u32) {
    put(bytes, at, &value.to_le_bytes());
}
fn put64(bytes: &mut [u8], at: usize, value: u64) {
    put(bytes, at, &value.to_le_bytes());
}

/// One region as the layout stores it: start address, pages, kind number.
type Raw = (u64, u64, u32);

/// Writes a structure by hand from the documented layout: the header, then
/// the regions from `header_size` on, then `trailing` bytes of later fields,
/// all counted in the stated length.
fn encode(major: u16, minor: u16, header_size: u32, regions: &[Raw], trailing: usize) -> Vec<u8> {
    let length = header_size as usize + 24 * regions.len() + trailing;
    let mut bytes = vec![0xEE; length.max(24)];
    put(&mut bytes, 0, b"BISMHAND");
    put16(&mut bytes, 8, major);
    put16(&mut bytes, 10, minor);
    put32(&mut bytes, 12, length as u32);
    put32(&mut bytes, 16, header_size);
    put32(&mut bytes, 20, regions.len() as u32);
    for (i, &(start, pages, kind)) in regions.iter().enumerate() {
        let entry = header_size as usize + 24 * i;
        put64(&mut bytes, entry, start);
        put64(&mut bytes, entry + 8, pages);
        put32(&mut bytes, entry + 16, kind);
        put32(&mut bytes, entry + 20, 0);
    }
    bytes
}

/// The base of the physical map the tests use, written out: the start of
/// the kernel's half.
const MAP_BASE: u64 = 0xFFFF_8000_0000_0000;
const TWO_MIB: u64 = 0x20_0000;

/// As [`encode`] for version 1.1 or later with a header of `header_size`
/// bytes, at least 40: the physical map's base at 24 and its reach at 32.
fn encode_map(minor: u16, header_size: u32, base: u64, reach: u64, regions: &[Raw]) -> Vec<u8> {
    let mut bytes = encode(1, minor, header_size, regions, 0);
    put64(&mut bytes, 24, base);
    put64(&mut bytes, 32, reach);
    bytes
}

/// As [`encode_map`] for version 1.2 or later with a header of
/// `header_size` bytes, at least 48: the ACPI root pointer's physical
/// address at 40.
fn encode_acpi(
    minor: u16,
    header_size: u32,
    base: u64,
    reach: u64,
    root: u64,
    regions: &[Raw],
) -> Vec<u8> {
    let mut bytes = encode_map(minor, header_size, base, reach, regions);
    put64(&mut bytes, 40, root);
    bytes
}

/// A display for the tests: the frame buffer's address, its size and the
/// mode information's 36 bytes.
type RawDisplay = (u64, u64, [u8; 36]);

/// No display: every field zero.
const NO_DISPLAY: RawDisplay = (0, 0, [0; 36]);

/// The mode information of a 1280 by 800 mode in blue-green-red format
/// with 1280 pixels a line, written field by field from UEFI 2.10,
/// section 12.9: version, width, height, format, four masks, pixels per
/// line.
fn mode_bytes() -> [u8; 36] {
    let mut mode = [0; 36];
    for (i, value) in [0u32, 1280, 800, 1, 0, 0, 0, 0, 1280].iter().enumerate() {
        put32(&mut mode, 4 * i, *value);
    }
    mode
}

/// As [`encode_acpi`] for version 1.3 or later with a header of
/// `header_size` bytes, at least 104: the frame buffer's address at 48,
/// its size at 56 and the mode's 36 bytes at 64; bytes 100 to 103 zero.
fn encode_display(
    minor: u16,
    header_size: u32,
    root: u64,
    (frame_buffer, size, mode): RawDisplay,
    regions: &[Raw],
) -> Vec<u8> {
    let mut bytes = encode_acpi(minor, header_size, MAP_BASE, TWO_MIB, root, regions);
    put64(&mut bytes, 48, frame_buffer);
    put64(&mut bytes, 56, size);
    put(&mut bytes, 64, &mode);
    put32(&mut bytes, 100, 0);
    bytes
}

/// Three regions of version 1.1, under a map reaching 2 MiB.
fn three_mapped() -> Vec<u8> {
    encode_map(
        1,
        40,
        MAP_BASE,
        TWO_MIB,
        &[(0, 16, 1), (16 * PAGE, 4, 2), (0x10_0000, 0x100, 1)],
    )
}

/// Three regions of version 1.0, as the reader tests start from.
fn three() -> Vec<u8> {
    encode(
        1,
        0,
        24,
        &[(0, 16, 1), (16 * PAGE, 4, 2), (0x10_0000, 0x100, 1)],
        0,
    )
}

fn refused(bytes: &[u8]) -> ReadError {
    Handoff::read(bytes).expect_err("the structure is refused")
}

fn read_back(bytes: &[u8]) -> Vec<Region> {
    Handoff::read(bytes)
        .expect("the structure is accepted")
        .regions()
        .collect()
}

/// What the builder writes, cut to the length it reports.
fn written(builder: &mut Builder) -> Vec<u8> {
    let mut out = vec![0u8; 4096];
    let length = builder.write(&mut out).expect("the structure is written");
    out.truncate(length);
    out
}

/// What the builder writes, read back.
fn finish(builder: &mut Builder) -> Vec<Region> {
    read_back(&written(builder))
}

// ---------------------------------------------------------------------------
// Firmware memory types (UEFI 2.10, section 7.2, `EFI_MEMORY_TYPE`).

macro_rules! firmware_type {
    ($($name:ident: $number:expr => $kind:ident,)*) => {
        $(
            #[test]
            fn $name() {
                assert_eq!(Kind::from_firmware_type($number), Kind::$kind);
            }
        )*
    };
}

firmware_type! {
    reserved_memory_type_is_reserved: 0 => Reserved,
    loader_code_is_loader: 1 => Loader,
    loader_data_is_loader: 2 => Loader,
    boot_services_code_is_boot_services: 3 => BootServices,
    boot_services_data_is_boot_services: 4 => BootServices,
    runtime_services_code_is_firmware_runtime: 5 => FirmwareRuntime,
    runtime_services_data_is_firmware_runtime: 6 => FirmwareRuntime,
    conventional_memory_is_usable: 7 => Usable,
    unusable_memory_is_reserved: 8 => Reserved,
    acpi_reclaim_memory_is_acpi_reclaimable: 9 => AcpiReclaimable,
    acpi_memory_nvs_is_acpi_preserved: 10 => AcpiPreserved,
    memory_mapped_io_is_device: 11 => Device,
    memory_mapped_io_port_space_is_device: 12 => Device,
    pal_code_is_reserved: 13 => Reserved,
    persistent_memory_is_persistent: 14 => Persistent,
    unaccepted_memory_is_reserved: 15 => Reserved,
    max_memory_type_is_reserved: 16 => Reserved,
    first_unassigned_number_is_reserved: 17 => Reserved,
    last_unassigned_number_is_reserved: 0x6FFF_FFFF => Reserved,
    first_oem_number_is_reserved: 0x7000_0000 => Reserved,
    last_oem_number_is_reserved: 0x7FFF_FFFF => Reserved,
    first_operating_system_number_is_reserved: 0x8000_0000 => Reserved,
    last_operating_system_number_is_reserved: 0xFFFF_FFFF => Reserved,
}

#[test]
fn only_conventional_memory_is_usable() {
    let mut random = Random(0x0DD_F1AE_0000_0001);
    let samples = (0..=0x1_0000u32)
        .chain((0..100_000).map(|_| random.next() as u32))
        .chain([0x6FFF_FFFF, 0x7000_0000, 0x7FFF_FFFF, 0x8000_0000, u32::MAX]);
    for number in samples {
        let kind = Kind::from_firmware_type(number);
        assert_eq!(kind == Kind::Usable, number == 7, "type {number:#x}");
    }
}

#[test]
fn kind_numbers_round_trip_and_unknown_numbers_are_reserved() {
    let kinds = [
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
    ];
    for (i, kind) in kinds.into_iter().enumerate() {
        assert_eq!(kind.number(), i as u32 + 1);
        assert_eq!(Kind::from_number(kind.number()), kind);
    }
    for unknown in [0, 11, 0x100, u32::MAX] {
        assert_eq!(Kind::from_number(unknown), Kind::Reserved, "{unknown}");
    }
}

// ---------------------------------------------------------------------------
// The builder.

#[test]
fn an_empty_map_is_written_with_no_regions() {
    let mut space = [Region::default(); 4];
    let mut builder = Builder::new(&mut space);
    assert_eq!(written(&mut builder), encode(1, 0, 24, &[], 0));
}

#[test]
fn the_written_layout_is_the_documented_one() {
    let mut space = [Region::default(); 4];
    let mut builder = Builder::new(&mut space);
    builder.add_firmware(CONVENTIONAL, 0, 16).unwrap();
    builder.add_firmware(LOADER_DATA, 16 * PAGE, 4).unwrap();
    builder
        .add_firmware(ACPI_RECLAIM, 0x10_0000, 0x100)
        .unwrap();
    let expected = encode(
        1,
        0,
        24,
        &[(0, 16, 1), (16 * PAGE, 4, 4), (0x10_0000, 0x100, 6)],
        0,
    );
    assert_eq!(written(&mut builder), expected);
}

#[test]
fn the_spare_bytes_of_each_entry_are_written_as_zero() {
    let mut space = [Region::default(); 4];
    let mut builder = Builder::new(&mut space);
    builder.add_firmware(CONVENTIONAL, 0, 16).unwrap();
    builder.add_firmware(LOADER_DATA, 16 * PAGE, 4).unwrap();
    builder.add_firmware(BOOT_DATA, 0x10_0000, 2).unwrap();
    // Bytes that were never zero, as memory reused for the structure may be.
    let mut out = [0xA5u8; 256];
    let length = builder.write(&mut out).unwrap();
    assert_eq!(length, HEADER_SIZE + 3 * REGION_SIZE);
    for entry in out[HEADER_SIZE..length].chunks_exact(REGION_SIZE) {
        assert_eq!(entry[20..24], [0; 4], "{entry:02x?}");
    }
    // Bytes past the structure are left as they were.
    assert!(out[length..].iter().all(|&byte| byte == 0xA5));
}

#[test]
fn setting_aside_from_the_middle_of_a_region() {
    let mut space = [Region::default(); 4];
    let mut builder = Builder::new(&mut space);
    builder.add_firmware(LOADER_DATA, 10 * PAGE, 10).unwrap();
    builder.set_aside_for_kernel(12 * PAGE, 3).unwrap();
    assert_eq!(
        finish(&mut builder),
        [
            at(10, 2, Kind::Loader),
            at(12, 3, Kind::Kernel),
            at(15, 5, Kind::Loader)
        ]
    );
}

#[test]
fn setting_aside_from_the_start_of_a_region() {
    let mut space = [Region::default(); 4];
    let mut builder = Builder::new(&mut space);
    builder.add_firmware(LOADER_DATA, 10 * PAGE, 10).unwrap();
    builder.set_aside_for_kernel(10 * PAGE, 3).unwrap();
    assert_eq!(
        finish(&mut builder),
        [at(10, 3, Kind::Kernel), at(13, 7, Kind::Loader)]
    );
}

#[test]
fn setting_aside_from_the_end_of_a_region() {
    let mut space = [Region::default(); 4];
    let mut builder = Builder::new(&mut space);
    builder.add_firmware(LOADER_DATA, 10 * PAGE, 10).unwrap();
    builder.set_aside_for_kernel(17 * PAGE, 3).unwrap();
    assert_eq!(
        finish(&mut builder),
        [at(10, 7, Kind::Loader), at(17, 3, Kind::Kernel)]
    );
}

#[test]
fn setting_aside_a_whole_region() {
    let mut space = [Region::default(); 1];
    let mut builder = Builder::new(&mut space);
    builder.add_firmware(LOADER_CODE, 10 * PAGE, 10).unwrap();
    builder.set_aside_for_kernel(10 * PAGE, 10).unwrap();
    assert_eq!(finish(&mut builder), [at(10, 10, Kind::Kernel)]);
}

#[test]
fn setting_aside_across_several_regions() {
    let mut space = [Region::default(); 8];
    let mut builder = Builder::new(&mut space);
    // Out of order, with the boot stage's code and data next to each other.
    builder.add_firmware(LOADER_DATA, 20 * PAGE, 10).unwrap();
    builder.add_firmware(LOADER_CODE, 10 * PAGE, 4).unwrap();
    builder.add_firmware(CONVENTIONAL, 40 * PAGE, 5).unwrap();
    builder.add_firmware(LOADER_DATA, 14 * PAGE, 6).unwrap();
    builder.set_aside_for_kernel(12 * PAGE, 13).unwrap();
    assert_eq!(
        finish(&mut builder),
        [
            at(10, 2, Kind::Loader),
            at(12, 13, Kind::Kernel),
            at(25, 5, Kind::Loader),
            at(40, 5, Kind::Usable),
        ]
    );
}

#[test]
fn neighbouring_set_asides_are_merged() {
    let mut space = [Region::default(); 8];
    let mut builder = Builder::new(&mut space);
    builder.add_firmware(LOADER_DATA, 10 * PAGE, 10).unwrap();
    builder.set_aside_for_kernel(14 * PAGE, 2).unwrap();
    builder.set_aside_for_kernel(12 * PAGE, 2).unwrap();
    assert_eq!(
        finish(&mut builder),
        [
            at(10, 2, Kind::Loader),
            at(12, 4, Kind::Kernel),
            at(16, 4, Kind::Loader)
        ]
    );
}

#[test]
fn neighbours_of_the_same_kind_are_merged_and_no_others() {
    let mut space = [Region::default(); 8];
    let mut builder = Builder::new(&mut space);
    builder.add_firmware(CONVENTIONAL, 0, 4).unwrap();
    builder.add_firmware(CONVENTIONAL, 4 * PAGE, 4).unwrap();
    // Two firmware types of one kind merge too.
    builder.add_firmware(BOOT_CODE, 8 * PAGE, 1).unwrap();
    builder.add_firmware(BOOT_DATA, 9 * PAGE, 1).unwrap();
    // The same kind after a gap does not.
    builder.add_firmware(BOOT_DATA, 11 * PAGE, 1).unwrap();
    // Nor a different kind without one.
    builder.add_firmware(CONVENTIONAL, 12 * PAGE, 1).unwrap();
    assert_eq!(
        finish(&mut builder),
        [
            at(0, 8, Kind::Usable),
            at(8, 2, Kind::BootServices),
            at(11, 1, Kind::BootServices),
            at(12, 1, Kind::Usable),
        ]
    );
}

#[test]
fn unsorted_input_is_written_sorted() {
    let mut space = [Region::default(); 8];
    let mut builder = Builder::new(&mut space);
    builder.add_firmware(CONVENTIONAL, 300 * PAGE, 1).unwrap();
    builder.add_firmware(RESERVED_TYPE, 100 * PAGE, 1).unwrap();
    builder.add_firmware(ACPI_RECLAIM, 200 * PAGE, 1).unwrap();
    builder.add_firmware(BOOT_DATA, 0, 1).unwrap();
    assert_eq!(
        finish(&mut builder),
        [
            at(0, 1, Kind::BootServices),
            at(100, 1, Kind::Reserved),
            at(200, 1, Kind::AcpiReclaimable),
            at(300, 1, Kind::Usable),
        ]
    );
}

#[test]
fn writing_twice_gives_the_same_structure() {
    let mut space = [Region::default(); 8];
    let mut builder = Builder::new(&mut space);
    builder.add_firmware(CONVENTIONAL, 4 * PAGE, 4).unwrap();
    builder.add_firmware(CONVENTIONAL, 0, 4).unwrap();
    let first = written(&mut builder);
    assert_eq!(written(&mut builder), first);
}

#[test]
fn overlapping_descriptors_are_refused() {
    let mut space = [Region::default(); 8];
    let mut builder = Builder::new(&mut space);
    builder.add_firmware(CONVENTIONAL, 10 * PAGE, 10).unwrap();
    for (first, pages) in [(5, 6), (19, 3), (12, 2), (5, 20), (10, 10), (19, 1)] {
        assert_eq!(
            builder.add_firmware(LOADER_DATA, first * PAGE, pages),
            Err(BuildError::Overlap),
            "pages {first}..{}",
            first + pages
        );
    }
    // Touching on either side is not overlapping.
    builder.add_firmware(LOADER_DATA, 5 * PAGE, 5).unwrap();
    builder.add_firmware(LOADER_DATA, 20 * PAGE, 5).unwrap();
    assert_eq!(
        finish(&mut builder),
        [
            at(5, 5, Kind::Loader),
            at(10, 10, Kind::Usable),
            at(20, 5, Kind::Loader)
        ]
    );
}

#[test]
fn a_descriptor_overlapping_a_set_aside_range_is_refused() {
    let mut space = [Region::default(); 8];
    let mut builder = Builder::new(&mut space);
    builder.add_firmware(LOADER_DATA, 10 * PAGE, 10).unwrap();
    builder.set_aside_for_kernel(12 * PAGE, 2).unwrap();
    assert_eq!(
        builder.add_firmware(CONVENTIONAL, 13 * PAGE, 1),
        Err(BuildError::Overlap)
    );
}

#[test]
fn a_descriptor_with_no_pages_is_skipped() {
    let mut space = [Region::default(); 1];
    let mut builder = Builder::new(&mut space);
    // Skipped before anything else is checked, so even these are fine.
    builder.add_firmware(CONVENTIONAL, 0x123, 0).unwrap();
    builder.add_firmware(CONVENTIONAL, u64::MAX, 0).unwrap();
    builder.add_firmware(CONVENTIONAL, 0, 1).unwrap();
    // It takes no space and does not overlap.
    builder.add_firmware(CONVENTIONAL, 0, 0).unwrap();
    assert_eq!(finish(&mut builder), [at(0, 1, Kind::Usable)]);
}

#[test]
fn an_unaligned_start_is_refused() {
    let mut space = [Region::default(); 4];
    let mut builder = Builder::new(&mut space);
    for start in [1, 0x800, 0xFFF, 0x1001] {
        assert_eq!(
            builder.add_firmware(CONVENTIONAL, start, 1),
            Err(BuildError::Unaligned),
            "{start:#x}"
        );
    }
    builder.add_firmware(LOADER_DATA, 0, 4).unwrap();
    assert_eq!(
        builder.set_aside_for_kernel(0x800, 1),
        Err(BuildError::Unaligned)
    );
    assert_eq!(finish(&mut builder), [at(0, 4, Kind::Loader)]);
}

#[test]
fn a_region_past_the_physical_limit_is_refused() {
    let top = PHYSICAL_LIMIT / PAGE;
    let mut space = [Region::default(); 4];
    let mut builder = Builder::new(&mut space);
    let cases = [
        // Ends one page past 2^52.
        (PHYSICAL_LIMIT - PAGE, 2),
        // Starts at 2^52.
        (PHYSICAL_LIMIT, 1),
        // The end does not fit in 64 bits.
        (u64::MAX - 0xFFF, 1),
        // The length does not fit in 64 bits.
        (0, u64::MAX),
        (0, u64::MAX / PAGE + 1),
        // Large but representable.
        (0, top + 1),
    ];
    for (start, pages) in cases {
        assert_eq!(
            builder.add_firmware(CONVENTIONAL, start, pages),
            Err(BuildError::BeyondPhysicalLimit),
            "{start:#x} + {pages:#x} pages"
        );
    }
    // Ending exactly at 2^52 is accepted.
    builder
        .add_firmware(LOADER_DATA, PHYSICAL_LIMIT - 4 * PAGE, 4)
        .unwrap();
    for (start, pages) in cases {
        assert_eq!(
            builder.set_aside_for_kernel(start, pages),
            Err(BuildError::BeyondPhysicalLimit),
            "{start:#x} + {pages:#x} pages"
        );
    }
    builder
        .set_aside_for_kernel(PHYSICAL_LIMIT - PAGE, 1)
        .unwrap();
    assert_eq!(
        finish(&mut builder),
        [at(top - 4, 3, Kind::Loader), at(top - 1, 1, Kind::Kernel)]
    );
}

#[test]
fn setting_aside_nothing_is_refused() {
    let mut space = [Region::default(); 4];
    let mut builder = Builder::new(&mut space);
    builder.add_firmware(LOADER_DATA, 0, 4).unwrap();
    assert_eq!(builder.set_aside_for_kernel(0, 0), Err(BuildError::Empty));
    // Even with a start that would be refused otherwise.
    assert_eq!(builder.set_aside_for_kernel(1, 0), Err(BuildError::Empty));
}

#[test]
fn setting_aside_memory_that_is_not_the_loaders_is_refused() {
    let mut space = [Region::default(); 8];
    let mut builder = Builder::new(&mut space);
    builder.add_firmware(LOADER_DATA, 10 * PAGE, 10).unwrap();
    builder.add_firmware(CONVENTIONAL, 20 * PAGE, 10).unwrap();
    builder.add_firmware(BOOT_DATA, 30 * PAGE, 10).unwrap();
    builder.add_firmware(LOADER_DATA, 41 * PAGE, 4).unwrap();
    builder.set_aside_for_kernel(10 * PAGE, 2).unwrap();
    let before = finish(&mut builder);
    let cases = [
        // Usable memory, which the firmware may still hand out.
        (20, 2),
        // Boot services memory.
        (30, 2),
        // Loader memory running on into usable memory.
        (18, 4),
        // Memory no descriptor covers, below, between and after.
        (0, 2),
        (8, 4),
        (40, 2),
        (44, 2),
        (100, 1),
        // Two loader regions with a page of nothing between them.
        (39, 3),
        // Already set aside, in part or whole.
        (10, 2),
        (11, 2),
    ];
    for (first, pages) in cases {
        assert_eq!(
            builder.set_aside_for_kernel(first * PAGE, pages),
            Err(BuildError::NotLoaderMemory),
            "pages {first}..{}",
            first + pages
        );
    }
    // A refusal changes nothing.
    assert_eq!(finish(&mut builder), before);
}

#[test]
fn adding_to_exactly_full_space_and_one_over() {
    let mut space = [Region::default(); 3];
    let mut builder = Builder::new(&mut space);
    for i in 0..3 {
        builder.add_firmware(CONVENTIONAL, 2 * i * PAGE, 1).unwrap();
    }
    assert_eq!(
        builder.add_firmware(CONVENTIONAL, 10 * PAGE, 1),
        Err(BuildError::Full)
    );
    assert_eq!(
        finish(&mut builder),
        [
            at(0, 1, Kind::Usable),
            at(2, 1, Kind::Usable),
            at(4, 1, Kind::Usable)
        ]
    );
}

#[test]
fn no_space_at_all_is_full_at_once() {
    let mut builder = Builder::new(&mut []);
    assert_eq!(
        builder.add_firmware(CONVENTIONAL, 0, 1),
        Err(BuildError::Full)
    );
    // A descriptor with no pages needs no space.
    builder.add_firmware(CONVENTIONAL, 0, 0).unwrap();
    assert_eq!(finish(&mut builder), []);
}

#[test]
fn setting_aside_needs_space_for_the_pieces_left_over() {
    // From the middle: two more regions. Exactly enough, then one short.
    let mut space = [Region::default(); 3];
    let mut builder = Builder::new(&mut space);
    builder.add_firmware(LOADER_DATA, 10 * PAGE, 10).unwrap();
    builder.set_aside_for_kernel(12 * PAGE, 1).unwrap();
    assert_eq!(finish(&mut builder).len(), 3);

    let mut space = [Region::default(); 2];
    let mut builder = Builder::new(&mut space);
    builder.add_firmware(LOADER_DATA, 10 * PAGE, 10).unwrap();
    assert_eq!(
        builder.set_aside_for_kernel(12 * PAGE, 1),
        Err(BuildError::Full)
    );
    // Nothing was changed by the refusal.
    assert_eq!(finish(&mut builder), [at(10, 10, Kind::Loader)]);
    // From the start: one more region, which fits.
    builder.set_aside_for_kernel(10 * PAGE, 1).unwrap();
    // Now full; the whole of a region needs no more space.
    assert_eq!(
        builder.set_aside_for_kernel(12 * PAGE, 1),
        Err(BuildError::Full)
    );
    builder.set_aside_for_kernel(11 * PAGE, 9).unwrap();
    assert_eq!(finish(&mut builder), [at(10, 10, Kind::Kernel)]);
}

#[test]
fn writing_into_exactly_enough_bytes_and_one_short() {
    let mut space = [Region::default(); 4];
    let mut builder = Builder::new(&mut space);
    builder.add_firmware(CONVENTIONAL, 0, 1).unwrap();
    builder.add_firmware(CONVENTIONAL, 4 * PAGE, 1).unwrap();
    // Merged neighbours take one entry, so the size counts the merged list.
    builder.add_firmware(CONVENTIONAL, PAGE, 1).unwrap();
    let needed = 24 + 2 * 24;
    let mut out = vec![0u8; needed - 1];
    assert_eq!(
        builder.write(&mut out),
        Err(BuildError::OutputTooSmall { needed })
    );
    let mut out = vec![0u8; needed];
    assert_eq!(builder.write(&mut out), Ok(needed));
    assert_eq!(
        read_back(&out),
        [at(0, 2, Kind::Usable), at(4, 1, Kind::Usable)]
    );
    // Too few bytes for even the header.
    assert_eq!(
        builder.write(&mut [0u8; 3]),
        Err(BuildError::OutputTooSmall { needed })
    );
}

#[test]
fn bytes_past_the_written_length_are_left_alone() {
    let mut space = [Region::default(); 4];
    let mut builder = Builder::new(&mut space);
    builder.add_firmware(CONVENTIONAL, 0, 1).unwrap();
    let mut out = vec![0xAB; 100];
    assert_eq!(builder.write(&mut out), Ok(48));
    assert!(out[48..].iter().all(|&b| b == 0xAB));
    // The reader takes the stated length, not the buffer's.
    assert_eq!(read_back(&out), [at(0, 1, Kind::Usable)]);
}

// ---------------------------------------------------------------------------
// The reader.

#[test]
fn reads_a_valid_structure() {
    let bytes = three();
    let handoff = Handoff::read(&bytes).expect("accepted");
    assert_eq!(
        handoff.regions().collect::<Vec<_>>(),
        [
            at(0, 16, Kind::Usable),
            at(16, 4, Kind::Kernel),
            at(256, 0x100, Kind::Usable)
        ]
    );
    assert_eq!(handoff.usable_pages(), 16 + 0x100);
}

#[test]
fn usable_pages_count_only_usable_memory() {
    let kinds = (1..=12).collect::<Vec<u32>>();
    let regions: Vec<Raw> = kinds
        .iter()
        .map(|&k| (u64::from(k) * 0x10_0000, u64::from(k), k))
        .collect();
    let bytes = encode(1, 0, 24, &regions, 0);
    let handoff = Handoff::read(&bytes).expect("accepted");
    assert_eq!(handoff.usable_pages(), 1);
    assert_eq!(handoff.regions().count(), 12);
}

#[test]
fn an_unknown_kind_reads_as_reserved_and_padding_is_ignored() {
    let mut bytes = encode(1, 0, 24, &[(0, 1, 99), (PAGE, 1, 1)], 0);
    put32(&mut bytes, 24 + 20, 0xFFFF_FFFF);
    assert_eq!(
        read_back(&bytes),
        [at(0, 1, Kind::Reserved), at(1, 1, Kind::Usable)]
    );
}

#[test]
fn refuses_too_few_bytes_for_the_header() {
    assert_eq!(refused(&[]), ReadError::Truncated);
    assert_eq!(refused(&three()[..23]), ReadError::Truncated);
    assert!(Handoff::read(&encode(1, 0, 24, &[], 0)).is_ok());
}

#[test]
fn refuses_a_wrong_marker() {
    for at in 0..8 {
        let mut bytes = three();
        bytes[at] ^= 0x20;
        assert_eq!(refused(&bytes), ReadError::BadMarker, "byte {at}");
    }
}

#[test]
fn refuses_another_major_version() {
    for (major, minor) in [(0, 0), (2, 0), (2, 5), (u16::MAX, u16::MAX)] {
        let mut bytes = three();
        put16(&mut bytes, 8, major);
        put16(&mut bytes, 10, minor);
        assert_eq!(
            refused(&bytes),
            ReadError::UnsupportedVersion { major, minor }
        );
    }
}

#[test]
fn accepts_a_newer_minor_version_and_skips_what_it_added() {
    // Version 1.7: the fields of 1.3, eight more header bytes, and sixteen
    // bytes of later fields after the regions.
    let mut bytes = encode(1, 7, 112, &[(0, 2, 1), (4 * PAGE, 1, 2)], 16);
    put64(&mut bytes, 24, MAP_BASE);
    put64(&mut bytes, 32, TWO_MIB);
    put64(&mut bytes, 40, 0x0F77_E014);
    put64(&mut bytes, 48, 0x8000_0000);
    put64(&mut bytes, 56, 0x100_0000);
    put(&mut bytes, 64, &mode_bytes());
    assert_eq!(
        read_back(&bytes),
        [at(0, 2, Kind::Usable), at(4, 1, Kind::Kernel)]
    );
    let handoff = Handoff::read(&bytes).unwrap();
    assert_eq!(
        handoff.physical_map(),
        Some(PhysicalMap {
            base: MAP_BASE,
            reach: TWO_MIB
        })
    );
    assert_eq!(handoff.acpi_root(), Some(0x0F77_E014));
    assert_eq!(
        handoff.display(),
        Some(Display {
            frame_buffer: 0x8000_0000,
            size: 0x100_0000,
            mode: mode_bytes()
        })
    );
    assert!(Handoff::read(&encode_display(u16::MAX, 104, 0, NO_DISPLAY, &[])).is_ok());
    // Every minor version from 3 on keeps 1.3's fields, and from 2 on 1.2's,
    // so its header must hold them.
    assert_eq!(
        refused(&encode_map(u16::MAX, 40, MAP_BASE, TWO_MIB, &[])),
        ReadError::BadHeaderSize
    );
    assert_eq!(
        refused(&encode_acpi(u16::MAX, 48, MAP_BASE, TWO_MIB, 0, &[])),
        ReadError::BadHeaderSize
    );
}

#[test]
fn reads_regions_at_the_stated_byte_offset_of_a_future_header() {
    // Version 1.7 adds one byte to the 104-byte header and three after the list.
    let regions = [(0, 2, 1), (4 * PAGE, 1, 2)];
    let mut bytes = encode_display(7, 105, 0, NO_DISPLAY, &regions);
    bytes.extend_from_slice(&[0xAA, 0xBB, 0xCC]);
    let length = bytes.len() as u32;
    put32(&mut bytes, 12, length);
    assert_eq!(
        read_back(&bytes),
        [at(0, 2, Kind::Usable), at(4, 1, Kind::Kernel)]
    );
}

// ---------------------------------------------------------------------------
// The ACPI root pointer's field (version 1.2).

#[test]
fn reads_the_acpi_root_pointer_of_version_1_2() {
    let regions = [(0, 16, 1), (16 * PAGE, 4, 6)];
    let bytes = encode_acpi(2, 48, MAP_BASE, TWO_MIB, 0x0F77_E014, &regions);
    let handoff = Handoff::read(&bytes).expect("accepted");
    assert_eq!(handoff.acpi_root(), Some(0x0F77_E014));
    assert_eq!(
        handoff.regions().collect::<Vec<_>>(),
        [at(0, 16, Kind::Usable), at(16, 4, Kind::AcpiReclaimable)]
    );
    // Not aligned: QEMU's ends in 0x014. Any value is passed on as it is;
    // the kernel decides what it may read.
    for root in [1, 0x14, u64::MAX, PHYSICAL_LIMIT] {
        let bytes = encode_acpi(2, 48, MAP_BASE, TWO_MIB, root, &regions);
        assert_eq!(Handoff::read(&bytes).unwrap().acpi_root(), Some(root));
    }
    // Zero means the firmware gave none.
    let bytes = encode_acpi(2, 48, MAP_BASE, TWO_MIB, 0, &regions);
    assert_eq!(Handoff::read(&bytes).unwrap().acpi_root(), None);
}

#[test]
fn versions_before_1_2_have_no_acpi_root_pointer() {
    // Version 1.1, whose header ends before the field; and version 1.1 and
    // 1.0 with longer headers, whose bytes 40 to 47 are not the field.
    let mut longer = encode_map(1, 48, MAP_BASE, TWO_MIB, &[(0, 1, 1)]);
    put64(&mut longer, 40, 0x0F77_E014);
    let mut old = encode(1, 0, 48, &[(0, 1, 1)], 0);
    put64(&mut old, 40, 0x0F77_E014);
    for bytes in [three_mapped(), longer, old, three()] {
        assert_eq!(Handoff::read(&bytes).unwrap().acpi_root(), None);
    }
}

#[test]
fn version_1_2_needs_a_header_with_the_acpi_root_pointer() {
    for size in [24, 40, 47] {
        let mut bytes = encode_acpi(2, 48, MAP_BASE, TWO_MIB, 0x1000, &[(0, 1, 1)]);
        put32(&mut bytes, 16, size);
        assert_eq!(refused(&bytes), ReadError::BadHeaderSize, "{size}");
    }
    // Version 1.2 still keeps 1.1's rules for the map's fields.
    for (base, reach) in BAD_MAPS {
        let bytes = encode_acpi(2, 48, base, reach, 0x1000, &[(0, 1, 1)]);
        assert_eq!(refused(&bytes), ReadError::BadPhysicalMap, "{base:#x}");
    }
}

#[test]
fn a_1_1_reader_reads_a_1_2_structure_as_1_1() {
    // What a reader of version 1.1 does with a structure of 1.2: it reads
    // the map at 24 and 32 and the regions from the stated header size, and
    // skips the bytes in between. The same bytes stated as minor version 1
    // stand for that reader: they keep its rules and give the same map and
    // regions.
    let mut space = [Region::default(); 4];
    let mut builder = Builder::new(&mut space);
    builder.add_firmware(CONVENTIONAL, 0, 16).unwrap();
    builder.add_firmware(ACPI_RECLAIM, 16 * PAGE, 4).unwrap();
    let map = PhysicalMap {
        base: MAP_BASE,
        reach: TWO_MIB,
    };
    builder.set_physical_map(map).unwrap();
    builder.set_acpi_root(16 * PAGE + 0x14).unwrap();
    let mut bytes = written(&mut builder);
    let new = Handoff::read(&bytes).unwrap();
    let (regions, root) = (new.regions().collect::<Vec<_>>(), new.acpi_root());
    assert_eq!(root, Some(16 * PAGE + 0x14));
    put16(&mut bytes, 10, 1);
    let old = Handoff::read(&bytes).expect("a 1.1 reader accepts it");
    assert_eq!(old.physical_map(), Some(map));
    assert_eq!(old.regions().collect::<Vec<_>>(), regions);
    assert_eq!(old.acpi_root(), None);
}

#[test]
fn the_builder_writes_the_acpi_root_pointer_as_documented() {
    let mut space = [Region::default(); 4];
    let mut builder = Builder::new(&mut space);
    builder.add_firmware(CONVENTIONAL, 0, 16).unwrap();
    builder.add_firmware(ACPI_RECLAIM, 16 * PAGE, 4).unwrap();
    let map = PhysicalMap {
        base: MAP_BASE,
        reach: TWO_MIB,
    };
    builder.set_physical_map(map).unwrap();
    // Without a root pointer, zero in its place (in version 1.3, with no
    // display).
    let regions = [(0, 16, 1), (16 * PAGE, 4, 6)];
    let none = encode_display(3, 104, 0, NO_DISPLAY, &regions);
    assert_eq!(written(&mut builder), none);
    builder.set_acpi_root(0x10_014).unwrap();
    let some = encode_display(3, 104, 0x10_014, NO_DISPLAY, &regions);
    assert_eq!(written(&mut builder), some);
    // Zero sets it back to none.
    builder.set_acpi_root(0).unwrap();
    assert_eq!(written(&mut builder), none);
}

#[test]
fn the_builder_refuses_an_acpi_root_pointer_without_a_map() {
    let mut space = [Region::default(); 4];
    let mut builder = Builder::new(&mut space);
    builder.add_firmware(CONVENTIONAL, 0, 16).unwrap();
    // Version 1.0 has no place for it, and 1.2 needs 1.1's map.
    assert_eq!(
        builder.set_acpi_root(0x10_014),
        Err(BuildError::AcpiRootWithoutMap)
    );
    assert_eq!(written(&mut builder), encode(1, 0, 24, &[(0, 16, 1)], 0));
}

// ---------------------------------------------------------------------------
// The display's fields (version 1.3).

/// QEMU's standard VGA frame buffer as a display might give it.
const SHOWN: RawDisplay = (0x8000_0000, 0x100_0000, [0; 36]);

fn display((frame_buffer, size, mode): RawDisplay) -> Display {
    Display {
        frame_buffer,
        size,
        mode,
    }
}

#[test]
fn reads_the_display_of_version_1_3() {
    let regions = [(0, 16, 1), (16 * PAGE, 4, 6)];
    let shown = (SHOWN.0, SHOWN.1, mode_bytes());
    let bytes = encode_display(3, 104, 0x0F77_E014, shown, &regions);
    let handoff = Handoff::read(&bytes).expect("accepted");
    assert_eq!(handoff.display(), Some(display(shown)));
    // The fields before it are read as in 1.2.
    assert_eq!(handoff.acpi_root(), Some(0x0F77_E014));
    assert_eq!(
        handoff.regions().collect::<Vec<_>>(),
        [at(0, 16, Kind::Usable), at(16, 4, Kind::AcpiReclaimable)]
    );
    // Each byte of the mode is passed on as it is, from offset 64.
    for byte in 0..36 {
        let mut mode = [0; 36];
        mode[byte] = 0xA0 + byte as u8;
        let bytes = encode_display(3, 104, 0, (SHOWN.0, SHOWN.1, mode), &regions);
        let read = Handoff::read(&bytes).unwrap().display().unwrap();
        assert_eq!(read.mode, mode, "byte {byte}");
    }
    // Any address and size are passed on unchecked, an address or a size
    // of zero among them; only both zero is none.
    for (frame_buffer, size) in [(0, 1), (1, 0), (u64::MAX, u64::MAX), (0x8000_0000, 4)] {
        let bytes = encode_display(3, 104, 0, (frame_buffer, size, [0; 36]), &regions);
        assert_eq!(
            Handoff::read(&bytes).unwrap().display(),
            Some(display((frame_buffer, size, [0; 36]))),
            "{frame_buffer:#x} {size:#x}"
        );
    }
    let mut bytes = encode_display(3, 104, 0, (0, 0, mode_bytes()), &regions);
    assert_eq!(Handoff::read(&bytes).unwrap().display(), None);
    // The last four bytes of the header are not read.
    put32(&mut bytes, 100, 0xFFFF_FFFF);
    assert_eq!(Handoff::read(&bytes).unwrap().display(), None);
}

#[test]
fn versions_before_1_3_have_no_display() {
    // Version 1.2 and older with headers long enough to hold the fields,
    // whose bytes 48 to 103 are not them.
    let regions = [(0, 1, 1)];
    let mut older = Vec::new();
    for minor in [0, 1, 2] {
        let mut bytes = encode_display(minor, 104, 0x1000, SHOWN, &regions);
        if minor == 0 {
            put64(&mut bytes, 24, 0);
            put64(&mut bytes, 32, 0);
        }
        older.push(bytes);
    }
    older.push(encode_acpi(2, 48, MAP_BASE, TWO_MIB, 0x1000, &regions));
    for bytes in older {
        assert_eq!(Handoff::read(&bytes).unwrap().display(), None);
    }
}

#[test]
fn version_1_3_needs_a_header_with_the_display() {
    for size in [24, 40, 48, 103] {
        let mut bytes = encode_display(3, 104, 0x1000, SHOWN, &[(0, 1, 1)]);
        put32(&mut bytes, 16, size);
        assert_eq!(refused(&bytes), ReadError::BadHeaderSize, "{size}");
    }
    // Version 1.3 still keeps 1.1's rules for the map's fields.
    for (base, reach) in BAD_MAPS {
        let mut bytes = encode_display(3, 104, 0x1000, SHOWN, &[(0, 1, 1)]);
        put64(&mut bytes, 24, base);
        put64(&mut bytes, 32, reach);
        assert_eq!(refused(&bytes), ReadError::BadPhysicalMap, "{base:#x}");
    }
}

#[test]
fn a_1_2_reader_reads_a_1_3_structure_as_1_2() {
    // As for 1.1 and 1.2: a 1.2 reader reads the root pointer at 40 and the
    // regions from the stated header size, and skips the display. The same
    // bytes stated as minor version 2 stand for that reader.
    let mut space = [Region::default(); 4];
    let mut builder = Builder::new(&mut space);
    builder.add_firmware(CONVENTIONAL, 0, 16).unwrap();
    builder.add_firmware(ACPI_RECLAIM, 16 * PAGE, 4).unwrap();
    let map = PhysicalMap {
        base: MAP_BASE,
        reach: TWO_MIB,
    };
    builder.set_physical_map(map).unwrap();
    builder.set_acpi_root(16 * PAGE + 0x14).unwrap();
    builder
        .set_display(Some(display((SHOWN.0, SHOWN.1, mode_bytes()))))
        .unwrap();
    let mut bytes = written(&mut builder);
    let new = Handoff::read(&bytes).unwrap();
    let regions = new.regions().collect::<Vec<_>>();
    assert!(new.display().is_some());
    put16(&mut bytes, 10, 2);
    let old = Handoff::read(&bytes).expect("a 1.2 reader accepts it");
    assert_eq!(old.physical_map(), Some(map));
    assert_eq!(old.acpi_root(), Some(16 * PAGE + 0x14));
    assert_eq!(old.regions().collect::<Vec<_>>(), regions);
    assert_eq!(old.display(), None);
}

#[test]
fn the_builder_writes_the_display_as_documented() {
    let mut space = [Region::default(); 4];
    let mut builder = Builder::new(&mut space);
    builder.add_firmware(CONVENTIONAL, 0, 16).unwrap();
    builder
        .set_physical_map(PhysicalMap {
            base: MAP_BASE,
            reach: TWO_MIB,
        })
        .unwrap();
    let regions = [(0, 16, 1)];
    let shown = (SHOWN.0, SHOWN.1, mode_bytes());
    builder.set_display(Some(display(shown))).unwrap();
    // Over bytes that were never zero: the header's last four bytes are
    // written as zero too.
    let mut out = vec![0xA5u8; 4096];
    let length = builder.write(&mut out).unwrap();
    assert_eq!(out[..length], encode_display(3, 104, 0, shown, &regions));
    // None writes zeros in every field.
    builder.set_display(None).unwrap();
    let mut out = vec![0xA5u8; 4096];
    let length = builder.write(&mut out).unwrap();
    assert_eq!(
        out[..length],
        encode_display(3, 104, 0, NO_DISPLAY, &regions)
    );
}

#[test]
fn the_builder_refuses_a_display_without_a_map() {
    let mut space = [Region::default(); 4];
    let mut builder = Builder::new(&mut space);
    builder.add_firmware(CONVENTIONAL, 0, 16).unwrap();
    // Version 1.0 has no place for it, and 1.3 needs 1.1's map.
    assert_eq!(
        builder.set_display(Some(display(SHOWN))),
        Err(BuildError::DisplayWithoutMap)
    );
    assert_eq!(written(&mut builder), encode(1, 0, 24, &[(0, 16, 1)], 0));
}

// ---------------------------------------------------------------------------
// The physical map's fields (version 1.1).

#[test]
fn reads_the_physical_map_of_version_1_1() {
    let bytes = three_mapped();
    let handoff = Handoff::read(&bytes).expect("accepted");
    assert_eq!(
        handoff.physical_map(),
        Some(PhysicalMap {
            base: MAP_BASE,
            reach: TWO_MIB
        })
    );
    assert_eq!(handoff.regions().count(), 3);
    // Version 1.0 has none.
    assert_eq!(Handoff::read(&three()).unwrap().physical_map(), None);
}

#[test]
fn version_1_1_needs_a_header_with_the_map() {
    for size in [24, 32, 39] {
        let mut bytes = three_mapped();
        put32(&mut bytes, 16, size);
        assert_eq!(refused(&bytes), ReadError::BadHeaderSize, "{size}");
    }
    // Version 1.0 with a longer header is still version 1.0: no map.
    let bytes = encode(1, 0, 40, &[(0, 1, 1)], 0);
    assert_eq!(Handoff::read(&bytes).unwrap().physical_map(), None);
}

/// Map fields the reader and the builder must refuse, as (base, reach).
const BAD_MAPS: [(u64, u64); 12] = [
    // The base in the lower half, or not on 2 MiB.
    (0x0000_7FFF_FFE0_0000, TWO_MIB),
    (0, TWO_MIB),
    (MAP_BASE + PAGE, TWO_MIB),
    (MAP_BASE + 1, TWO_MIB),
    // No reach, or a reach not of whole 2 MiB.
    (MAP_BASE, 0),
    (MAP_BASE, PAGE),
    (MAP_BASE, TWO_MIB + PAGE),
    // Past the top of the range: the whole top half from its start, more
    // than 2^52 bytes, and 2 MiB more than is left above a base.
    (MAP_BASE, 0x8000_0000_0000),
    (MAP_BASE, PHYSICAL_LIMIT),
    (0xFFFF_FFFF_FFE0_0000, 2 * TWO_MIB),
    (0xFFFF_FFFF_FFE0_0000, TWO_MIB),
    (MAP_BASE, u64::MAX - 0x1F_FFFF),
];

#[test]
fn refuses_damaged_map_fields() {
    for (base, reach) in BAD_MAPS {
        let bytes = encode_map(1, 40, base, reach, &[(0, 1, 1)]);
        assert_eq!(
            refused(&bytes),
            ReadError::BadPhysicalMap,
            "{base:#x} {reach:#x}"
        );
    }
    // The edges that are fine: all of the top half but its last 2 MiB, and
    // a map that ends 2 MiB below the top of the range.
    for (base, reach) in [
        (MAP_BASE, 0x7FFF_FFE0_0000),
        (0xFFFF_FFFF_FFC0_0000, TWO_MIB),
    ] {
        let bytes = encode_map(1, 40, base, reach, &[(0, 1, 1)]);
        assert!(Handoff::read(&bytes).is_ok(), "{base:#x} {reach:#x}");
    }
}

#[test]
fn refuses_memory_past_the_maps_reach_but_not_devices() {
    // Usable memory in the second 2 MiB, under a map of the first.
    let bytes = encode_map(1, 40, MAP_BASE, TWO_MIB, &[(0, 1, 1), (TWO_MIB, 1, 1)]);
    assert_eq!(refused(&bytes), ReadError::MemoryPastMap { index: 1 });
    // Ending exactly at the reach is inside it.
    let bytes = encode_map(1, 40, MAP_BASE, TWO_MIB, &[(TWO_MIB - PAGE, 1, 1)]);
    assert!(Handoff::read(&bytes).is_ok());
    // Kinds 1 to 7 must be inside; a device (8), persistent memory (9),
    // reserved memory (10) and unknown numbers, read as reserved, need not.
    // QEMU lists a reserved range at 1012 GiB, far past any reach.
    for kind in 1..=12u32 {
        let bytes = encode_map(1, 40, MAP_BASE, TWO_MIB, &[(TWO_MIB - PAGE, 2, kind)]);
        if kind >= 8 {
            assert!(Handoff::read(&bytes).is_ok(), "kind {kind}");
        } else {
            assert_eq!(
                refused(&bytes),
                ReadError::MemoryPastMap { index: 0 },
                "kind {kind}"
            );
        }
    }
}

macro_rules! in_physical_map {
    ($($name:ident: $kind:ident => $covered:expr,)*) => {
        $(
            #[test]
            fn $name() {
                assert_eq!(Kind::$kind.in_physical_map(), $covered);
            }
        )*
    };
}

in_physical_map! {
    usable_memory_is_in_the_map: Usable => true,
    the_kernels_memory_is_in_the_map: Kernel => true,
    boot_services_memory_is_in_the_map: BootServices => true,
    loader_memory_is_in_the_map: Loader => true,
    firmware_runtime_memory_is_in_the_map: FirmwareRuntime => true,
    acpi_reclaimable_memory_is_in_the_map: AcpiReclaimable => true,
    acpi_preserved_memory_is_in_the_map: AcpiPreserved => true,
    device_registers_are_not_in_the_map: Device => false,
    persistent_memory_is_not_in_the_map: Persistent => false,
    reserved_memory_is_not_in_the_map: Reserved => false,
}

#[test]
fn exactly_firmware_types_1_to_7_9_and_10_are_in_the_map() {
    // UEFI 2.10, section 7.2: loader code and data, boot-services code and
    // data, runtime-services code and data, conventional memory, ACPI
    // reclaimable memory and ACPI NVS.
    let mut random = Random(0x0DD_F1AE_0000_0002);
    let samples = (0..=0x1_0000u32)
        .chain((0..100_000).map(|_| random.next() as u32))
        .chain([0x7000_0000, 0x8000_0000, u32::MAX]);
    for number in samples {
        let covered = matches!(number, 1..=7 | 9 | 10);
        assert_eq!(
            Kind::from_firmware_type(number).in_physical_map(),
            covered,
            "type {number:#x}"
        );
    }
}

#[test]
fn the_builder_writes_the_map_as_documented() {
    let mut space = [Region::default(); 4];
    let mut builder = Builder::new(&mut space);
    builder.add_firmware(CONVENTIONAL, 0, 16).unwrap();
    builder.add_firmware(LOADER_DATA, 16 * PAGE, 4).unwrap();
    // A device and reserved memory beyond the map's reach are allowed: the
    // reserved range is the one QEMU lists at 1012 GiB.
    builder.add_firmware(11, 0xFEC0_0000, 1).unwrap();
    builder
        .add_firmware(RESERVED_TYPE, 0xFD_0000_0000, 0x30_0000)
        .unwrap();
    builder
        .set_physical_map(PhysicalMap {
            base: MAP_BASE,
            reach: 2 * TWO_MIB,
        })
        .unwrap();
    // Version 1.3, since a map is given, with no ACPI root pointer and no
    // display.
    let mut expected = encode_display(
        3,
        104,
        0,
        NO_DISPLAY,
        &[
            (0, 16, 1),
            (16 * PAGE, 4, 4),
            (0xFEC0_0000, 1, 8),
            (0xFD_0000_0000, 0x30_0000, 10),
        ],
    );
    put64(&mut expected, 32, 2 * TWO_MIB);
    assert_eq!(written(&mut builder), expected);
}

#[test]
fn the_builder_refuses_bad_map_fields_and_memory_past_them() {
    for (base, reach) in BAD_MAPS {
        let mut space = [Region::default(); 4];
        let mut builder = Builder::new(&mut space);
        assert_eq!(
            builder.set_physical_map(PhysicalMap { base, reach }),
            Err(BuildError::BadPhysicalMap),
            "{base:#x} {reach:#x}"
        );
        // Refused, so it writes version 1.0.
        assert_eq!(written(&mut builder), encode(1, 0, 24, &[], 0));
    }
    let mut space = [Region::default(); 4];
    let mut builder = Builder::new(&mut space);
    builder.add_firmware(CONVENTIONAL, 0, 16).unwrap();
    builder.add_firmware(BOOT_DATA, TWO_MIB - PAGE, 2).unwrap();
    builder
        .set_physical_map(PhysicalMap {
            base: MAP_BASE,
            reach: TWO_MIB,
        })
        .unwrap();
    let mut out = [0xA5u8; 256];
    assert_eq!(
        builder.write(&mut out),
        Err(BuildError::MemoryPastMap {
            start: TWO_MIB - PAGE
        })
    );
    // Nothing was written.
    assert!(out.iter().all(|&byte| byte == 0xA5));
}

#[test]
fn refuses_a_length_past_the_bytes() {
    let mut bytes = three();
    let length = bytes.len() as u32;
    put32(&mut bytes, 12, length + 1);
    assert_eq!(refused(&bytes), ReadError::LengthPastEnd);
    put32(&mut bytes, 12, u32::MAX);
    assert_eq!(refused(&bytes), ReadError::LengthPastEnd);
    // Bytes past the stated length are not read.
    let mut bytes = three();
    bytes.extend([0xFF; 30]);
    assert_eq!(read_back(&bytes).len(), 3);
}

#[test]
fn refuses_a_header_size_that_does_not_fit() {
    for size in [0, 1, 23] {
        let mut bytes = three();
        put32(&mut bytes, 16, size);
        assert_eq!(refused(&bytes), ReadError::BadHeaderSize, "{size}");
    }
    // Past the stated length, though inside the bytes.
    let mut bytes = encode(1, 0, 24, &[], 0);
    bytes.extend([0; 8]);
    put32(&mut bytes, 16, 25);
    assert_eq!(refused(&bytes), ReadError::BadHeaderSize);
    put32(&mut bytes, 16, u32::MAX);
    assert_eq!(refused(&bytes), ReadError::BadHeaderSize);
    // A header as long as the whole structure, with no regions.
    put32(&mut bytes, 12, 32);
    put32(&mut bytes, 16, 32);
    assert!(Handoff::read(&bytes).is_ok());
}

#[test]
fn refuses_regions_past_the_stated_length() {
    let mut bytes = three();
    put32(&mut bytes, 20, 4);
    assert_eq!(refused(&bytes), ReadError::RegionsPastLength);
    put32(&mut bytes, 20, u32::MAX);
    assert_eq!(refused(&bytes), ReadError::RegionsPastLength);
    // Inside the bytes but past the stated length.
    let mut bytes = three();
    let length = bytes.len() as u32;
    // A fourth entry, after the third.
    bytes.extend([0; 24]);
    put64(&mut bytes, 96, 0x20_0000);
    put64(&mut bytes, 104, 1);
    put32(&mut bytes, 112, 1);
    put32(&mut bytes, 20, 4);
    assert_eq!(refused(&bytes), ReadError::RegionsPastLength);
    put32(&mut bytes, 12, length + 24);
    assert!(Handoff::read(&bytes).is_ok());
    // Fewer regions than fit is fine: the rest is later fields.
    assert_eq!(read_back(&bytes).len(), 4);
    put32(&mut bytes, 20, 1);
    assert_eq!(read_back(&bytes).len(), 1);
}

#[test]
fn refuses_a_region_that_is_not_whole_pages_below_the_limit() {
    let bad: [(u64, u64); 6] = [
        (0x800, 1),
        (PAGE, 0),
        (PHYSICAL_LIMIT - PAGE, 2),
        (PHYSICAL_LIMIT, 1),
        (u64::MAX - 0xFFF, 1),
        (PAGE, u64::MAX),
    ];
    for (start, pages) in bad {
        let bytes = encode(1, 0, 24, &[(0, 1, 1), (start, pages, 1)], 0);
        assert_eq!(
            refused(&bytes),
            ReadError::BadRegion { index: 1 },
            "{start:#x} + {pages:#x} pages"
        );
    }
    let bytes = encode(1, 0, 24, &[(PHYSICAL_LIMIT - PAGE, 1, 1)], 0);
    assert!(Handoff::read(&bytes).is_ok());
}

#[test]
fn refuses_regions_out_of_order_or_overlapping() {
    let cases: [[Raw; 3]; 4] = [
        // Out of order.
        [(0, 1, 1), (8 * PAGE, 1, 1), (4 * PAGE, 1, 1)],
        // Overlapping the one before.
        [(0, 1, 1), (4 * PAGE, 4, 1), (7 * PAGE, 2, 1)],
        // Starting at the same address.
        [(0, 1, 1), (4 * PAGE, 1, 1), (4 * PAGE, 1, 2)],
        // Inside the one before.
        [(0, 1, 1), (4 * PAGE, 8, 1), (5 * PAGE, 1, 2)],
    ];
    for regions in cases {
        let bytes = encode(1, 0, 24, &regions, 0);
        assert_eq!(
            refused(&bytes),
            ReadError::NotSorted { index: 2 },
            "{regions:x?}"
        );
    }
    // Touching, and of the same kind, is accepted: only the builder merges.
    let bytes = encode(1, 0, 24, &[(0, 4, 1), (4 * PAGE, 4, 1)], 0);
    assert_eq!(read_back(&bytes).len(), 2);
}

// ---------------------------------------------------------------------------
// Randomised tests.

/// A tiny xorshift generator (Marsaglia, 2003) so the randomised tests are the
/// same on every run without a dependency.
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, limit: usize) -> usize {
        (self.next() % limit as u64) as usize
    }
}

/// A firmware type and the kind the model expects for it, weighted towards
/// the loader's memory so that set-asides often succeed.
const TYPES: [(u32, Kind); 9] = [
    (LOADER_CODE, Kind::Loader),
    (LOADER_DATA, Kind::Loader),
    (LOADER_DATA, Kind::Loader),
    (CONVENTIONAL, Kind::Usable),
    (CONVENTIONAL, Kind::Usable),
    (BOOT_DATA, Kind::BootServices),
    (RESERVED_TYPE, Kind::Reserved),
    (ACPI_RECLAIM, Kind::AcpiReclaimable),
    (0x8000_0001, Kind::Reserved),
];

/// A start address and page count: mostly whole pages among the first 96,
/// sometimes an unaligned start, a range near or past 2^52, or a page count
/// whose length does not fit in 64 bits.
fn random_range(random: &mut Random) -> (u64, u64) {
    match random.below(16) {
        0 => (
            random.below(96) as u64 * PAGE + 1 + random.below(4095) as u64,
            1 + random.below(4) as u64,
        ),
        1 => (
            PHYSICAL_LIMIT - random.below(4) as u64 * PAGE,
            random.below(5) as u64,
        ),
        2 => (
            random.below(96) as u64 * PAGE,
            u64::MAX - random.below(2) as u64,
        ),
        _ => (random.below(96) as u64 * PAGE, random.below(25) as u64),
    }
}

/// The model of a map: the kind of each page the firmware described.
type Model = BTreeMap<u64, Kind>;

/// The page numbers of a range the model accepts, or the error it predicts
/// for the checks every range goes through.
fn model_pages(start: u64, pages: u64) -> Result<std::ops::Range<u64>, BuildError> {
    if !start.is_multiple_of(PAGE) {
        return Err(BuildError::Unaligned);
    }
    let end = u128::from(start) + u128::from(pages) * u128::from(PAGE);
    if end > u128::from(PHYSICAL_LIMIT) {
        return Err(BuildError::BeyondPhysicalLimit);
    }
    Ok(start / PAGE..start / PAGE + pages)
}

fn model_add(model: &mut Model, kind: Kind, start: u64, pages: u64) -> Result<(), BuildError> {
    if pages == 0 {
        return Ok(());
    }
    let range = model_pages(start, pages)?;
    if range.clone().any(|page| model.contains_key(&page)) {
        return Err(BuildError::Overlap);
    }
    model.extend(range.map(|page| (page, kind)));
    Ok(())
}

fn model_set_aside(model: &mut Model, start: u64, pages: u64) -> Result<(), BuildError> {
    if pages == 0 {
        return Err(BuildError::Empty);
    }
    let range = model_pages(start, pages)?;
    if range
        .clone()
        .any(|page| model.get(&page) != Some(&Kind::Loader))
    {
        return Err(BuildError::NotLoaderMemory);
    }
    model.extend(range.map(|page| (page, Kind::Kernel)));
    Ok(())
}

/// Random firmware maps and set-asides, each operation's result compared with
/// the model's prediction, then the written structure compared with the model
/// page by page.
#[test]
fn random_maps_match_a_page_by_page_model() {
    let mut random = Random(0x5EED_4A4D_0FF0_0001);
    let (mut set_aside, mut refused_ops) = (0, 0);
    for case in 0..20_000 {
        // At most 16 operations, each adding at most two regions, so the
        // space never runs out; running out is tested on its own above.
        let mut space = [Region::default(); 32];
        let mut builder = Builder::new(&mut space);
        let mut model = Model::new();
        for _ in 0..1 + random.below(16) {
            let (start, pages) = random_range(&mut random);
            let (got, expected) = if random.below(3) == 0 {
                // Often a range inside the model's loader memory.
                let loader: Vec<u64> = model
                    .iter()
                    .filter(|(_, kind)| **kind == Kind::Loader)
                    .map(|(page, _)| *page)
                    .collect();
                let (start, pages) = if !loader.is_empty() && random.below(2) == 0 {
                    let first = loader[random.below(loader.len())];
                    (first * PAGE, 1 + random.below(6) as u64)
                } else {
                    (start, pages)
                };
                let got = builder.set_aside_for_kernel(start, pages);
                if got.is_ok() {
                    set_aside += 1;
                }
                (got, model_set_aside(&mut model, start, pages))
            } else {
                let (firmware_type, kind) = TYPES[random.below(TYPES.len())];
                (
                    builder.add_firmware(firmware_type, start, pages),
                    model_add(&mut model, kind, start, pages),
                )
            };
            if got.is_err() {
                refused_ops += 1;
            }
            assert_eq!(got, expected, "case {case}");
        }

        let bytes = written(&mut builder);
        let handoff = Handoff::read(&bytes).expect("the reader accepts the builder's output");
        let regions: Vec<Region> = handoff.regions().collect();
        let mut pages = Model::new();
        for (i, region) in regions.iter().enumerate() {
            if i > 0 {
                let before = regions[i - 1];
                assert!(
                    before.end() < region.start || before.kind != region.kind,
                    "case {case}: {before:?} and {region:?} were not merged"
                );
            }
            let first = region.start / PAGE;
            pages.extend((first..first + region.pages).map(|page| (page, region.kind)));
        }
        assert_eq!(pages, model, "case {case}");
        let usable = model.values().filter(|kind| **kind == Kind::Usable).count();
        assert_eq!(handoff.usable_pages(), usable as u64, "case {case}");
    }
    // Every outcome must be common, or the test explores too little.
    assert!(
        set_aside > 5_000 && refused_ops > 5_000,
        "{set_aside} set aside, {refused_ops} refused"
    );
}

/// Damages a valid structure tens of thousands of times and checks that the
/// reader never panics and never reports a region outside the bytes or one
/// that breaks the rules it checks.
#[test]
fn damaged_structures_are_refused_or_stay_inside_the_bytes() {
    let regions: [Raw; 6] = [
        (0, 16, 1),
        (16 * PAGE, 4, 2),
        (20 * PAGE, 12, 4),
        (0x10_0000, 0x100, 3),
        (0x20_0000, 8, 8),
        (PHYSICAL_LIMIT - PAGE, 1, 10),
    ];
    let valid = encode(1, 0, 24, &regions, 8);
    // Each field a mutation is aimed at, with its width in bytes.
    let mut fields: Vec<(usize, usize)> = vec![(8, 2), (10, 2), (12, 4), (16, 4), (20, 4)];
    for i in 0..regions.len() {
        fields.extend([(0, 8), (8, 8), (16, 4)].map(|(f, w)| (24 + 24 * i + f, w)));
    }
    damage_many(valid, &fields, 0x5EED_B15B_4A4D_0001);
}

/// The same for version 1.1, with the physical map's fields among the
/// targets: an accepted structure's map must keep the rules and reach past
/// every region but a device's.
#[test]
fn damaged_structures_with_a_map_are_refused_or_keep_its_rules() {
    let regions: [Raw; 5] = [
        (0, 16, 1),
        (16 * PAGE, 4, 2),
        (0x10_0000, 0x100, 3),
        (0x40_0000, 8, 10),
        (0xFEC0_0000, 1, 8),
    ];
    let mut valid = encode(1, 1, 40, &regions, 8);
    put64(&mut valid, 24, MAP_BASE);
    put64(&mut valid, 32, 0x60_0000);
    let mut fields: Vec<(usize, usize)> =
        vec![(8, 2), (10, 2), (12, 4), (16, 4), (20, 4), (24, 8), (32, 8)];
    for i in 0..regions.len() {
        fields.extend([(0, 8), (8, 8), (16, 4)].map(|(f, w)| (40 + 24 * i + f, w)));
    }
    damage_many(valid, &fields, 0x5EED_B15B_4A4D_0002);
}

/// The same for version 1.2, with the ACPI root pointer among the targets,
/// which any accepted structure must report only from minor version 2 on
/// and never as zero.
#[test]
fn damaged_structures_with_an_acpi_root_are_refused_or_keep_the_rules() {
    let regions: [Raw; 4] = [
        (0, 16, 1),
        (16 * PAGE, 4, 6),
        (0x10_0000, 0x100, 3),
        (0xFEC0_0000, 1, 8),
    ];
    let mut valid = encode(1, 2, 48, &regions, 8);
    put64(&mut valid, 24, MAP_BASE);
    put64(&mut valid, 32, 0x60_0000);
    put64(&mut valid, 40, 16 * PAGE + 0x14);
    let mut fields: Vec<(usize, usize)> = vec![
        (8, 2),
        (10, 2),
        (12, 4),
        (16, 4),
        (20, 4),
        (24, 8),
        (32, 8),
        (40, 8),
    ];
    for i in 0..regions.len() {
        fields.extend([(0, 8), (8, 8), (16, 4)].map(|(f, w)| (48 + 24 * i + f, w)));
    }
    damage_many(valid, &fields, 0x5EED_B15B_4A4D_0003);
}

/// The same for version 1.3, with the display's fields among the targets,
/// which any accepted structure must report only from minor version 3 on,
/// as they are, and never with both address and size zero.
#[test]
fn damaged_structures_with_a_display_are_refused_or_keep_the_rules() {
    let regions: [Raw; 3] = [(0, 16, 1), (16 * PAGE, 4, 6), (0x10_0000, 0x100, 3)];
    let mut valid = encode(1, 3, 104, &regions, 8);
    put64(&mut valid, 24, MAP_BASE);
    put64(&mut valid, 32, 0x60_0000);
    put64(&mut valid, 40, 16 * PAGE + 0x14);
    put64(&mut valid, 48, 0x8000_0000);
    put64(&mut valid, 56, 0x100_0000);
    put(&mut valid, 64, &mode_bytes());
    put32(&mut valid, 100, 0);
    let mut fields: Vec<(usize, usize)> = vec![
        (10, 2),
        (12, 4),
        (16, 4),
        (20, 4),
        (40, 8),
        (48, 8),
        (56, 8),
        (64, 4),
        (76, 4),
        (96, 4),
    ];
    for i in 0..regions.len() {
        fields.extend([(0, 8), (8, 8), (16, 4)].map(|(f, w)| (104 + 24 * i + f, w)));
    }
    damage_many(valid, &fields, 0x5EED_B15B_4A4D_0004);
}

/// Damages `valid` 50,000 times, each time in one to four of `fields`
/// (offset, width) or bytes, and sometimes cut short, and checks what the
/// reader accepts.
fn damage_many(mut valid: Vec<u8>, fields: &[(usize, usize)], seed: u64) {
    let length = valid.len();
    // Bytes past the stated length, so that a larger length can still fit.
    valid.extend([0; 64]);
    let total = valid.len();
    let interesting = [
        0,
        1,
        23,
        24,
        25,
        48,
        length as u64,
        total as u64,
        PAGE,
        PHYSICAL_LIMIT,
        u64::from(u32::MAX),
        u64::MAX,
        40,
        104,
        TWO_MIB,
        MAP_BASE,
        0xFFFF_FFFF_FFE0_0000,
    ];
    let put_field = |bytes: &mut Vec<u8>, (at, width): (usize, usize), value: u64| {
        put(bytes, at, &value.to_le_bytes()[..width]);
    };

    let mut random = Random(seed);
    let (mut accepted, mut rejected) = (0, 0);
    for case in 0..50_000 {
        let mut bytes = valid.clone();
        for _ in 0..1 + random.below(4) {
            match random.below(3) {
                // Any byte becomes any value.
                0 => {
                    let at = random.below(total);
                    bytes[at] = random.next() as u8;
                }
                // A field becomes a value near an edge.
                1 => {
                    let field = fields[random.below(fields.len())];
                    let value = interesting[random.below(interesting.len())];
                    let delta = random.below(3) as u64;
                    put_field(&mut bytes, field, value.wrapping_sub(delta));
                }
                // A field becomes any value.
                _ => {
                    let field = fields[random.below(fields.len())];
                    put_field(&mut bytes, field, random.next());
                }
            }
        }
        // Sometimes the bytes are also cut short.
        if random.below(4) == 0 {
            bytes.truncate(random.below(total + 1));
        }
        match Handoff::read(&bytes) {
            Err(_) => rejected += 1,
            Ok(handoff) => {
                accepted += 1;
                let inside = bytes.as_ptr_range();
                let table = handoff.table.as_ptr_range();
                assert!(
                    inside.start <= table.start.cast() && table.end.cast() <= inside.end,
                    "case {case}: the regions are outside the bytes"
                );
                let minor = u16::from_le_bytes([bytes[10], bytes[11]]);
                match handoff.acpi_root() {
                    Some(root) => {
                        assert!(minor >= 2 && root != 0, "case {case}: {root:#x}");
                        assert_eq!(root, get_u64(&bytes, 40), "case {case}");
                    }
                    None => assert!(minor < 2 || get_u64(&bytes, 40) == 0, "case {case}"),
                }
                match handoff.display() {
                    Some(display) => {
                        assert!(minor >= 3, "case {case}: {display:x?}");
                        assert_eq!(display.frame_buffer, get_u64(&bytes, 48), "case {case}");
                        assert_eq!(display.size, get_u64(&bytes, 56), "case {case}");
                        assert!(display.frame_buffer != 0 || display.size != 0, "{case}");
                        assert_eq!(display.mode[..], bytes[64..100], "case {case}");
                    }
                    None => assert!(
                        minor < 3 || get_u64(&bytes, 48) == 0 && get_u64(&bytes, 56) == 0,
                        "case {case}"
                    ),
                }
                let map = handoff.physical_map();
                if let Some(map) = map {
                    assert!(map.base >= MAP_BASE, "case {case}: {map:x?}");
                    assert_eq!(map.base % TWO_MIB, 0, "case {case}: {map:x?}");
                    assert_eq!(map.reach % TWO_MIB, 0, "case {case}: {map:x?}");
                    assert!(
                        map.reach > 0 && map.reach <= PHYSICAL_LIMIT,
                        "case {case}: {map:x?}"
                    );
                    assert!(map.base.checked_add(map.reach).is_some(), "case {case}");
                }
                let mut end = 0;
                let mut sum = 0;
                for region in handoff.regions() {
                    assert!(region.start >= end, "case {case}: {region:?}");
                    assert_eq!(region.start % PAGE, 0, "case {case}: {region:?}");
                    assert!(region.pages > 0, "case {case}: {region:?}");
                    end = region.start + region.pages * PAGE;
                    assert!(end <= PHYSICAL_LIMIT, "case {case}: {region:?}");
                    if let Some(map) = map
                        && region.kind.in_physical_map()
                    {
                        assert!(end <= map.reach, "case {case}: {region:?} {map:x?}");
                    }
                    if region.kind == Kind::Usable {
                        sum += region.pages;
                    }
                }
                assert_eq!(handoff.usable_pages(), sum, "case {case}");
            }
        }
    }
    // Both outcomes must be common, or the test explores too little.
    assert!(
        accepted > 1_000 && rejected > 1_000,
        "{accepted} accepted, {rejected} rejected"
    );
}
