//! Building the hand-off structure for the kernel, once boot services have
//! ended, from the memory map they left and the ranges the boot stage gave
//! the kernel. `docs/handoff.md` describes the structure.
//!
//! This file has no firmware or hardware code, so `xtask` also compiles it
//! on the development machine (with `#[path]`) and `cargo test --package
//! xtask` runs the tests at the bottom.

use bismuth_elf::place::MAX_SEGMENTS;
use bismuth_handoff::{BuildError, Builder, Display, PhysicalMap, Region};

use crate::leave;

/// How many ranges the boot stage sets aside for the kernel at most: one
/// per segment, the stack, and the block of table frames.
pub const KERNEL_RANGES: usize = MAX_SEGMENTS + 2;

/// How many regions the builder needs room for, for a map of at most
/// `descriptors` descriptors: one each, and two more for each range set
/// aside, which may split a region of loader memory into three. The builder
/// counts its space before merging neighbours, so nothing is saved by them.
pub fn space_for(descriptors: usize) -> usize {
    descriptors.saturating_add(2 * KERNEL_RANGES)
}

/// Why the structure could not be built.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandoffFailure {
    /// The builder refused the firmware descriptor starting here.
    Descriptor {
        /// Its physical start.
        start: u64,
        /// What the builder returned.
        error: BuildError,
    },
    /// The builder refused to set aside the kernel's range starting here.
    SetAside {
        /// Its physical start.
        start: u64,
        /// What the builder returned.
        error: BuildError,
    },
    /// The builder could not write the structure.
    Write(BuildError),
    /// The builder refused the physical map's fields.
    PhysicalMap(BuildError),
}

/// `EFI_ACPI_TABLE_GUID`, `{0x8868e871, 0xe4f1, 0x11d3, {0xbc, 0x22, 0x00,
/// 0x80, 0xc7, 0x3c, 0x88, 0x81}}`: the configuration table entry of the
/// ACPI 2.0 and later root pointer (UEFI 2.10, section 4.6.1.1, "Industry
/// Standard Configuration Tables"), in the byte order an `EFI_GUID` has in
/// memory (appendix A): the first three fields little-endian, the last
/// eight bytes as written.
pub const ACPI_20_GUID: [u8; 16] = [
    0x71, 0xE8, 0x68, 0x88, 0xF1, 0xE4, 0xD3, 0x11, 0xBC, 0x22, 0x00, 0x80, 0xC7, 0x3C, 0x88, 0x81,
];

/// `ACPI_TABLE_GUID`, `{0xeb9d2d30, 0x2d88, 0x11d3, {0x9a, 0x16, 0x00,
/// 0x90, 0x27, 0x3f, 0xc1, 0x4d}}`: the entry of the ACPI 1.0 root pointer
/// (the same section), in the same byte order.
pub const ACPI_10_GUID: [u8; 16] = [
    0x30, 0x2D, 0x9D, 0xEB, 0x88, 0x2D, 0xD3, 0x11, 0x9A, 0x16, 0x00, 0x90, 0x27, 0x3F, 0xC1, 0x4D,
];

/// The physical address of the ACPI root pointer among the firmware's
/// configuration table entries (each a GUID's bytes and an address): the
/// ACPI 2.0 entry's if there is one, else the ACPI 1.0 entry's, else zero,
/// which the hand-off structure reads as none. The first entry of each
/// GUID counts; nothing at the address is read or checked here.
pub fn acpi_root(entries: impl IntoIterator<Item = ([u8; 16], u64)>) -> u64 {
    let (mut newer, mut older) = (None, None);
    for (guid, address) in entries {
        if guid == ACPI_20_GUID {
            newer.get_or_insert(address);
        } else if guid == ACPI_10_GUID {
            older.get_or_insert(address);
        }
    }
    newer.or(older).unwrap_or(0)
}

/// Builds the structure into `out` from the firmware's `map`, stepping by
/// `descriptor_size`, with each range of `kernel` (a physical start and a
/// number of pages) set aside as the kernel's, `physical` as the map of
/// physical memory and `acpi_root` as the ACPI root pointer's address
/// (zero for none) and `display` as the firmware's display (`None` for
/// none), using `space` as the builder's working space. Returns the
/// structure's length.
///
/// The map's descriptors go in as [`leave::descriptors`] reads them, so
/// memory the firmware marks for a specific purpose goes in as reserved.
/// With no modern header fields, the builder writes a version 1.0 header
/// followed by the same regions. The legacy boot fixture uses that form.
pub fn build(
    map: &[u8],
    descriptor_size: usize,
    kernel: impl IntoIterator<Item = (u64, u64)>,
    modern: Option<(PhysicalMap, u64, Option<Display>)>,
    space: &mut [Region],
    out: &mut [u8],
) -> Result<usize, HandoffFailure> {
    let mut builder = Builder::new(space);
    if let Some((physical, acpi_root, display)) = modern {
        builder
            .set_physical_map(physical)
            .map_err(HandoffFailure::PhysicalMap)?;
        builder
            .set_acpi_root(acpi_root)
            .map_err(HandoffFailure::PhysicalMap)?;
        builder
            .set_display(display)
            .map_err(HandoffFailure::PhysicalMap)?;
    }
    for descriptor in leave::descriptors(map, descriptor_size) {
        builder
            .add_firmware(descriptor.firmware_type, descriptor.start, descriptor.pages)
            .map_err(|error| HandoffFailure::Descriptor {
                start: descriptor.start,
                error,
            })?;
    }
    for (start, pages) in kernel {
        builder
            .set_aside_for_kernel(start, pages)
            .map_err(|error| HandoffFailure::SetAside { start, error })?;
    }
    builder.write(out).map_err(HandoffFailure::Write)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bismuth_handoff::{Handoff, Kind};

    const STRIDE: usize = 48;
    /// A physical map over the first gigabyte, past every test map's memory.
    const MAP: PhysicalMap = PhysicalMap {
        base: 0xFFFF_8000_0000_0000,
        reach: 1 << 30,
    };

    #[test]
    fn the_physical_map_is_written_and_held_to_the_memory() {
        let map = map(&[(7, 0, 16), (11, 0xFEC0_0000, 1)]);
        let mut space = [Region::default(); 4];
        let mut out = [0u8; 4096];
        let length =
            build(&map, STRIDE, [], Some((MAP, 0, None)), &mut space, &mut out).expect("built");
        let read = Handoff::read(&out[..length]).expect("readable");
        assert_eq!(read.physical_map(), Some(MAP));
        // Bad fields, and memory past the reach, are refused.
        let bad = PhysicalMap { reach: 0, ..MAP };
        assert_eq!(
            build(&map, STRIDE, [], Some((bad, 0, None)), &mut space, &mut out),
            Err(HandoffFailure::PhysicalMap(BuildError::BadPhysicalMap))
        );
        let short = PhysicalMap {
            reach: 0x20_0000,
            ..MAP
        };
        let past = self::map(&[(7, 0, 16), (4, 0x20_0000, 1)]);
        assert_eq!(
            build(
                &past,
                STRIDE,
                [],
                Some((short, 0, None)),
                &mut space,
                &mut out
            ),
            Err(HandoffFailure::Write(BuildError::MemoryPastMap {
                start: 0x20_0000
            }))
        );
    }

    #[test]
    fn the_acpi_root_pointer_is_written_as_given() {
        let map = map(&[(7, 0, 16), (9, 0x10_000, 4)]);
        let mut space = [Region::default(); 4];
        let mut out = [0u8; 4096];
        for root in [0x10_014, 0] {
            let length = build(
                &map,
                STRIDE,
                [],
                Some((MAP, root, None)),
                &mut space,
                &mut out,
            )
            .expect("built");
            let read = Handoff::read(&out[..length]).expect("readable");
            assert_eq!(read.acpi_root(), Some(root).filter(|root| *root != 0));
        }
    }

    #[test]
    fn the_display_is_written_as_given() {
        let map = map(&[(7, 0, 16)]);
        let mut space = [Region::default(); 4];
        let mut out = [0u8; 4096];
        let mut mode = [0; 36];
        mode[4] = 0x05;
        mode[35] = 0x05;
        let shown = Display {
            frame_buffer: 0x8000_0000,
            size: 0x40_0000,
            mode,
        };
        for display in [Some(shown), None] {
            let length = build(
                &map,
                STRIDE,
                [],
                Some((MAP, 0, display)),
                &mut space,
                &mut out,
            )
            .expect("built");
            let read = Handoff::read(&out[..length]).expect("readable");
            assert_eq!(read.display(), display);
        }
    }

    /// A GUID's bytes in memory, from its fields as the specification
    /// writes them (UEFI 2.10, appendix A): the 32-bit and two 16-bit
    /// fields little-endian, then the eight bytes in order.
    fn guid(first: u32, second: u16, third: u16, rest: [u8; 8]) -> [u8; 16] {
        let mut bytes = [0; 16];
        bytes[..4].copy_from_slice(&first.to_le_bytes());
        bytes[4..6].copy_from_slice(&second.to_le_bytes());
        bytes[6..8].copy_from_slice(&third.to_le_bytes());
        bytes[8..].copy_from_slice(&rest);
        bytes
    }

    #[test]
    fn the_acpi_guids_are_the_specifications_in_memory_order() {
        let newer = [0xbc, 0x22, 0x00, 0x80, 0xc7, 0x3c, 0x88, 0x81];
        let older = [0x9a, 0x16, 0x00, 0x90, 0x27, 0x3f, 0xc1, 0x4d];
        assert_eq!(ACPI_20_GUID, guid(0x8868_e871, 0xe4f1, 0x11d3, newer));
        assert_eq!(ACPI_10_GUID, guid(0xeb9d_2d30, 0x2d88, 0x11d3, older));
    }

    #[test]
    fn the_acpi_2_0_root_pointer_comes_first_then_the_1_0_one() {
        // Other tables, such as SMBIOS's, are passed over.
        let smbios = guid(0xeb9d_2d31, 0x2d88, 0x11d3, [0; 8]);
        let entries = [
            (smbios, 0x1000),
            (ACPI_10_GUID, 0x0F77_E000),
            (ACPI_20_GUID, 0x0F77_E014),
        ];
        assert_eq!(acpi_root(entries), 0x0F77_E014);
        assert_eq!(acpi_root([entries[0], entries[1]]), 0x0F77_E000);
        assert_eq!(acpi_root([entries[0]]), 0);
        assert_eq!(acpi_root([]), 0);
        // The first of each counts.
        let twice = [(ACPI_20_GUID, 0x2000), (ACPI_20_GUID, 0x3000)];
        assert_eq!(acpi_root(twice), 0x2000);
    }

    /// A descriptor as section 7.2 lays it out, at the offsets written as
    /// numbers: type at 0, start at 8, pages at 24, attributes at 32.
    fn descriptor(kind: u32, start: u64, pages: u64, attribute: u64) -> Vec<u8> {
        let mut bytes = vec![0; STRIDE];
        bytes[0..4].copy_from_slice(&kind.to_le_bytes());
        bytes[8..16].copy_from_slice(&start.to_le_bytes());
        bytes[24..32].copy_from_slice(&pages.to_le_bytes());
        bytes[32..40].copy_from_slice(&attribute.to_le_bytes());
        bytes
    }

    fn map(descriptors: &[(u32, u64, u64)]) -> Vec<u8> {
        descriptors
            .iter()
            .flat_map(|&(kind, start, pages)| descriptor(kind, start, pages, 0))
            .collect()
    }

    fn regions(out: &[u8]) -> Vec<Region> {
        Handoff::read(out).expect("readable").regions().collect()
    }

    #[test]
    fn the_kernels_ranges_are_set_aside_from_loader_memory() {
        // Free memory, then loader data holding the kernel's pages, then
        // boot-services data.
        let map = map(&[(7, 0, 16), (2, 0x10_000, 16), (4, 0x20_000, 4)]);
        let mut space = [Region::default(); 3 + 2 * 2];
        let mut out = [0u8; 4096];
        let kernel = [(0x11_000, 2), (0x18_000, 1)];
        let length = build(
            &map,
            STRIDE,
            kernel,
            Some((MAP, 0, None)),
            &mut space,
            &mut out,
        )
        .expect("built");
        let region = |start, pages, kind| Region { start, pages, kind };
        let modern = regions(&out[..length]);
        let length = build(&map, STRIDE, kernel, None, &mut space, &mut out).expect("legacy");
        let legacy = Handoff::read(&out[..length]).expect("readable legacy hand-off");
        assert_eq!(&out[..8], b"BISMHAND");
        assert_eq!(&out[8..12], &[1, 0, 0, 0]);
        assert_eq!(&out[12..16], &(24u32 + 7 * 24).to_le_bytes());
        assert_eq!(&out[16..20], &24u32.to_le_bytes());
        assert_eq!(&out[20..24], &7u32.to_le_bytes());
        assert_eq!(length, 24 + 7 * 24);
        assert_eq!(legacy.physical_map(), None);
        assert_eq!(legacy.acpi_root(), None);
        assert_eq!(legacy.display(), None);
        assert_eq!(legacy.regions().collect::<Vec<_>>(), modern);
        assert_eq!(
            regions(&out[..length]),
            [
                region(0, 16, Kind::Usable),
                region(0x10_000, 1, Kind::Loader),
                region(0x11_000, 2, Kind::Kernel),
                region(0x13_000, 5, Kind::Loader),
                region(0x18_000, 1, Kind::Kernel),
                region(0x19_000, 7, Kind::Loader),
                region(0x20_000, 4, Kind::BootServices),
            ]
        );
    }

    #[test]
    fn specific_purpose_memory_goes_in_as_reserved() {
        let mut map = descriptor(7, 0, 16, 1 << 18);
        map.extend(descriptor(7, 0x10_000, 4, 0));
        let mut space = [Region::default(); 2];
        let mut out = [0u8; 4096];
        let length =
            build(&map, STRIDE, [], Some((MAP, 0, None)), &mut space, &mut out).expect("built");
        let read = Handoff::read(&out[..length]).expect("readable");
        assert_eq!(read.usable_pages(), 4);
        assert_eq!(read.regions().next().map(|r| r.kind), Some(Kind::Reserved));
    }

    #[test]
    fn the_space_is_exactly_enough_for_the_worst_case() {
        // Every range in the middle of a loader descriptor of its own, so
        // each splits it into three.
        let descriptors: Vec<_> = (0..KERNEL_RANGES as u64 + 5)
            .map(|i| (2, i * 0x10_000, 16))
            .collect();
        let map = map(&descriptors);
        let kernel: Vec<_> = (0..KERNEL_RANGES as u64)
            .map(|i| (i * 0x10_000 + 0x4_000, 2))
            .collect();
        let needed = space_for(descriptors.len());
        let mut out = [0u8; 4096];
        let mut space = vec![Region::default(); needed];
        assert!(
            build(
                &map,
                STRIDE,
                kernel.clone(),
                Some((MAP, 0, None)),
                &mut space,
                &mut out
            )
            .is_ok()
        );
        let mut space = vec![Region::default(); needed - 1];
        assert!(matches!(
            build(
                &map,
                STRIDE,
                kernel,
                Some((MAP, 0, None)),
                &mut space,
                &mut out
            ),
            Err(HandoffFailure::SetAside {
                error: BuildError::Full,
                ..
            })
        ));
    }

    #[test]
    fn each_refusal_names_where_it_happened() {
        let mut space = [Region::default(); 8];
        let mut out = [0u8; 4096];
        // Overlapping descriptors.
        let overlap = map(&[(7, 0, 16), (4, 0x8_000, 16)]);
        assert_eq!(
            build(
                &overlap,
                STRIDE,
                [],
                Some((MAP, 0, None)),
                &mut space,
                &mut out
            ),
            Err(HandoffFailure::Descriptor {
                start: 0x8_000,
                error: BuildError::Overlap
            })
        );
        // A kernel range in free memory.
        let free = map(&[(7, 0, 16)]);
        assert_eq!(
            build(
                &free,
                STRIDE,
                [(0x1_000, 1)],
                Some((MAP, 0, None)),
                &mut space,
                &mut out
            ),
            Err(HandoffFailure::SetAside {
                start: 0x1_000,
                error: BuildError::NotLoaderMemory
            })
        );
        // Too little room for the structure.
        assert_eq!(
            build(
                &free,
                STRIDE,
                [],
                Some((MAP, 0, None)),
                &mut space,
                &mut out[..30]
            ),
            Err(HandoffFailure::Write(BuildError::OutputTooSmall {
                needed: 128
            }))
        );
    }

    #[test]
    fn the_stated_stride_is_followed() {
        // Read with the specification's 40 bytes, the second descriptor's
        // fields come from the wrong place.
        let map = map(&[(7, 0, 16), (7, 0x10_000, 4)]);
        let mut space = [Region::default(); 8];
        let mut out = [0u8; 4096];
        let length =
            build(&map, STRIDE, [], Some((MAP, 0, None)), &mut space, &mut out).expect("built");
        assert_eq!(
            Handoff::read(&out[..length]).map(|h| h.usable_pages()),
            Ok(20)
        );
        assert_ne!(
            build(&map, 40, [], Some((MAP, 0, None)), &mut space, &mut out)
                .map(|length| Handoff::read(&out[..length]).map(|h| h.usable_pages())),
            Ok(Ok(20))
        );
    }
}
