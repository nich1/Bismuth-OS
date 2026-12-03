//! The disk image the boot test gives QEMU's NVMe controller: a small GUID
//! Partition Table written here, deterministically, so that the kernel's
//! first read from the disk (`docs/kernel.md`, "Reaching a device", "The
//! first read") has a table to find and the boot test knows every value it
//! prints. Test tooling only: the kernel has no writer.
//!
//! The layout is the one the `bismuth-gpt` reader checks (UEFI 2.10, chapter
//! 5, as that library reads it): a protective MBR in block 0, the primary
//! header in block 1 and its entry array from block 2, the backup's entry
//! array just before the last block and the backup header in it; each
//! header's CRC-32 over its 92 bytes with the field taken as zero, and the
//! entry arrays' over their bytes. The CRC is worked out here, bit by bit,
//! not with the library's table, so that the round trip in the tests checks
//! one against the other.

/// The image's block size and size: 1 MiB of 512-byte blocks, as the empty
/// image it replaces.
pub const BLOCK_BYTES: u64 = 512;
pub const BLOCKS: u64 = 2048;
/// The entries in each array and their size: the usual 128 of 128 bytes,
/// 16 KiB, 32 blocks.
pub const ENTRIES: u32 = 128;
pub const ENTRY_BYTES: u32 = 128;

/// A GUID in its text form's fields: the first three stored little-endian,
/// the last eight bytes in order (UEFI 2.10, appendix A).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Guid {
    pub a: u32,
    pub b: u16,
    pub c: u16,
    pub d: [u8; 8],
}

impl Guid {
    /// The 16 bytes as stored on disk.
    pub fn bytes(self) -> [u8; 16] {
        let mut out = [0; 16];
        out[0..4].copy_from_slice(&self.a.to_le_bytes());
        out[4..6].copy_from_slice(&self.b.to_le_bytes());
        out[6..8].copy_from_slice(&self.c.to_le_bytes());
        out[8..16].copy_from_slice(&self.d);
        out
    }

    /// The text form, upper case.
    pub fn text(self) -> String {
        let d = self.d;
        format!(
            "{:08X}-{:04X}-{:04X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}",
            self.a, self.b, self.c, d[0], d[1], d[2], d[3], d[4], d[5], d[6], d[7]
        )
    }
}

/// One partition: its entry's index in the array, its type and own GUIDs,
/// its first and last blocks (the last included) and its name.
#[derive(Debug, Clone, Copy)]
pub struct Partition {
    pub index: u32,
    pub type_guid: Guid,
    pub unique: Guid,
    pub first: u64,
    pub last: u64,
    pub name: &'static str,
}

/// The disk's own GUID. Made up for the test, as are the type GUIDs below:
/// none is a type the firmware acts on (no EFI system partition), so QEMU's
/// firmware does not try to boot from the disk.
pub const DISK: Guid = Guid {
    a: 0xB15A_0001,
    b: 0x2026,
    c: 0x4E93,
    d: [0x9A, 0x51, 0x00, 0x11, 0x22, 0x33, 0x44, 0x55],
};
const BOOT_TYPE: Guid = Guid {
    a: 0xB15A_7001,
    b: 0x0001,
    c: 0x4000,
    d: [0x80, 0x00, 0x42, 0x49, 0x53, 0x4D, 0x55, 0x54],
};
const DATA_TYPE: Guid = Guid {
    a: 0xB15A_7002,
    b: 0x0002,
    c: 0x4000,
    d: [0x80, 0x00, 0x42, 0x49, 0x53, 0x4D, 0x55, 0x54],
};

/// The three partitions: in entries 0, 1 and 3, so that the unused entry 2
/// is skipped, the last named with letters outside ASCII and a double
/// quote, which the kernel shows as `?`.
pub const PARTITIONS: [Partition; 3] = [
    Partition {
        index: 0,
        type_guid: BOOT_TYPE,
        unique: Guid {
            a: 0x0A1B_2C3D,
            b: 0x4E5F,
            c: 0x4071,
            d: [0x82, 0x93, 0xA4, 0xB5, 0xC6, 0xD7, 0xE8, 0xF9],
        },
        first: 64,
        last: 575,
        name: "bismuth boot",
    },
    Partition {
        index: 1,
        type_guid: DATA_TYPE,
        unique: Guid {
            a: 0xF0E1_D2C3,
            b: 0xB4A5,
            c: 0x4697,
            d: [0x88, 0x79, 0x6A, 0x5B, 0x4C, 0x3D, 0x2E, 0x1F],
        },
        first: 576,
        last: 1535,
        name: "bismuth data",
    },
    Partition {
        index: 3,
        type_guid: DATA_TYPE,
        unique: Guid {
            a: 0x1122_3344,
            b: 0x5566,
            c: 0x4778,
            d: [0x89, 0x9A, 0xAB, 0xBC, 0xCD, 0xDE, 0xEF, 0xF0],
        },
        first: 1536,
        last: 1983,
        name: "\u{dc}n\u{ef}code \"3\"",
    },
];

/// The blocks one entry array takes.
pub const ARRAY_BLOCKS: u64 = (ENTRIES as u64 * ENTRY_BYTES as u64).div_ceil(BLOCK_BYTES);
/// The first and last blocks partitions may use: after the primary's array,
/// and before the backup's.
pub const FIRST_USABLE: u64 = 2 + ARRAY_BLOCKS;
pub const LAST_USABLE: u64 = BLOCKS - 1 - ARRAY_BLOCKS - 1;

/// The CRC-32 the table's checksums use: reflected, polynomial 0xEDB88320,
/// started at all ones and inverted at the end, a bit at a time.
pub fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

/// The entry array: each partition's 128 bytes at its index.
fn array() -> Vec<u8> {
    let mut bytes = vec![0u8; (ENTRIES * ENTRY_BYTES) as usize];
    for p in &PARTITIONS {
        let at = (p.index * ENTRY_BYTES) as usize;
        let entry = &mut bytes[at..at + ENTRY_BYTES as usize];
        entry[0..16].copy_from_slice(&p.type_guid.bytes());
        entry[16..32].copy_from_slice(&p.unique.bytes());
        entry[32..40].copy_from_slice(&p.first.to_le_bytes());
        entry[40..48].copy_from_slice(&p.last.to_le_bytes());
        for (i, unit) in p.name.encode_utf16().take(36).enumerate() {
            entry[56 + 2 * i..58 + 2 * i].copy_from_slice(&unit.to_le_bytes());
        }
    }
    bytes
}

/// A header of 92 bytes in block `at`, the other copy's in `other`, its
/// array from `entries`.
fn header(at: u64, other: u64, entries: u64, array_crc: u32) -> [u8; 92] {
    let mut h = [0u8; 92];
    h[0..8].copy_from_slice(b"EFI PART");
    h[8..12].copy_from_slice(&0x0001_0000u32.to_le_bytes());
    h[12..16].copy_from_slice(&92u32.to_le_bytes());
    h[24..32].copy_from_slice(&at.to_le_bytes());
    h[32..40].copy_from_slice(&other.to_le_bytes());
    h[40..48].copy_from_slice(&FIRST_USABLE.to_le_bytes());
    h[48..56].copy_from_slice(&LAST_USABLE.to_le_bytes());
    h[56..72].copy_from_slice(&DISK.bytes());
    h[72..80].copy_from_slice(&entries.to_le_bytes());
    h[80..84].copy_from_slice(&ENTRIES.to_le_bytes());
    h[84..88].copy_from_slice(&ENTRY_BYTES.to_le_bytes());
    h[88..92].copy_from_slice(&array_crc.to_le_bytes());
    let crc = crc32(&h);
    h[16..20].copy_from_slice(&crc.to_le_bytes());
    h
}

/// The image: a protective MBR, both headers and both arrays, every other
/// byte zero.
pub fn image() -> Vec<u8> {
    let block = BLOCK_BYTES as usize;
    let mut disk = vec![0u8; (BLOCKS * BLOCK_BYTES) as usize];
    // The protective record, the first of four at 446: type 0xEE from block
    // 1 to the end, its CHS fields as UEFI 2.10, 5.2.3, gives them.
    let record = &mut disk[446..462];
    record[1..4].copy_from_slice(&[0x00, 0x02, 0x00]);
    record[4] = 0xEE;
    record[5..8].copy_from_slice(&[0xFF, 0xFF, 0xFF]);
    record[8..12].copy_from_slice(&1u32.to_le_bytes());
    let size = u32::try_from(BLOCKS - 1).unwrap_or(u32::MAX);
    record[12..16].copy_from_slice(&size.to_le_bytes());
    disk[510] = 0x55;
    disk[511] = 0xAA;
    let entries = array();
    let array_crc = crc32(&entries);
    let last = BLOCKS - 1;
    let backup_array = last - ARRAY_BLOCKS;
    disk[block..block + 92].copy_from_slice(&header(1, last, 2, array_crc));
    disk[2 * block..2 * block + entries.len()].copy_from_slice(&entries);
    let at = (backup_array * BLOCK_BYTES) as usize;
    disk[at..at + entries.len()].copy_from_slice(&entries);
    let at = (last * BLOCK_BYTES) as usize;
    disk[at..at + 92].copy_from_slice(&header(last, 1, backup_array, array_crc));
    disk
}

/// The image with one bit of the primary header's checksum turned over, so
/// that header is refused and the backup used.
pub fn image_with_bad_primary() -> Vec<u8> {
    let mut disk = image();
    disk[BLOCK_BYTES as usize + 16] ^= 1;
    disk
}

/// A partition's name as the kernel shows it: each character from a space
/// to a tilde as it is, but the double quote, and `?` for any other.
pub fn shown(name: &str) -> String {
    name.chars()
        .map(|c| match c {
            '"' => '?',
            ' '..='~' => c,
            _ => '?',
        })
        .collect()
}

/// Rebuild the independent 1 MiB sfdisk image on 4 KiB blocks. The
/// checked-in records are byte offset, length and data, with zeroes in
/// the gaps (see `gpt/tests/data/sfdisk.md`).
pub fn sfdisk_4k() -> Vec<u8> {
    let mut disk = vec![0; 1 << 20];
    let mut records = include_bytes!("../../gpt/tests/data/sfdisk-4096.bin").as_slice();
    while !records.is_empty() {
        let offset = u64::from_le_bytes(records[..8].try_into().unwrap()) as usize;
        let length = u32::from_le_bytes(records[8..12].try_into().unwrap()) as usize;
        disk[offset..offset + length].copy_from_slice(&records[12..12 + length]);
        records = &records[12 + length..];
    }
    disk
}

#[cfg(test)]
mod tests {
    use super::*;
    use bismuth_gpt::{BlockSize, Disk, Outcome, Reader, Step, TableCopy};

    /// Reads `disk` with the library's reader, as the kernel does.
    fn read(disk: &[u8]) -> (Outcome, Vec<u8>) {
        let mut reader = Reader::new(
            Disk::new(BlockSize::B512, BLOCKS).unwrap(),
            u64::from(ENTRIES * ENTRY_BYTES),
        );
        let mut last = Vec::new();
        loop {
            match reader.step() {
                Step::Done(outcome) => return (outcome, last),
                Step::Read(run) => {
                    let at = (run.first * BLOCK_BYTES) as usize;
                    last = disk[at..at + (run.count * BLOCK_BYTES) as usize].to_vec();
                    reader.give(&last).unwrap();
                }
            }
        }
    }

    #[test]
    fn the_crc_is_the_usual_one() {
        // Its check value over the ASCII digits.
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(b"123456789"), bismuth_gpt::crc32(b"123456789"));
        assert_eq!(crc32(b""), 0);
    }

    #[test]
    fn the_image_reads_back_as_written() {
        let disk = image();
        assert_eq!(disk.len(), 1 << 20);
        let (outcome, array) = read(&disk);
        let Outcome::Found(table) = outcome else {
            panic!("{outcome:?}");
        };
        assert_eq!(table.copy, TableCopy::Primary);
        assert_eq!(table.primary, Ok(()));
        assert_eq!(table.backup, Ok(()));
        assert_eq!(table.backup_lba, BLOCKS - 1);
        assert!(matches!(
            table.mbr,
            bismuth_gpt::Mbr::Protective { index: 0, .. }
        ));
        let header = table.header;
        assert_eq!(header.disk_guid().to_string(), DISK.text());
        assert_eq!(header.usable(), (34, 2014));
        assert_eq!((header.entry_count(), header.entry_size()), (128, 128));
        let found: Vec<_> = table.partitions(&array).collect();
        assert_eq!(found.len(), PARTITIONS.len());
        for (read, written) in found.iter().zip(&PARTITIONS) {
            assert_eq!(read.index, written.index);
            assert_eq!(read.type_guid.to_string(), written.type_guid.text());
            assert_eq!(read.unique_guid.to_string(), written.unique.text());
            assert_eq!((read.first, read.last), (written.first, written.last));
            assert_eq!(read.name.to_string(), written.name);
        }
        assert_eq!(shown(PARTITIONS[2].name), "?n?code ?3?");
    }

    #[test]
    fn a_bad_primary_checksum_is_refused_and_the_backup_used() {
        let (outcome, _) = read(&image_with_bad_primary());
        let Outcome::Found(table) = outcome else {
            panic!("{outcome:?}");
        };
        assert_eq!(table.copy, TableCopy::Backup);
        assert_eq!(table.primary, Err(bismuth_gpt::Error::HeaderChecksum));
        assert_eq!(table.header.my_lba(), BLOCKS - 1);
    }

    #[test]
    fn the_image_is_the_same_every_time() {
        assert_eq!(image(), image());
        assert_ne!(image(), image_with_bad_primary());
    }
}
