//! Reads a GUID Partition Table (GPT) from blocks the caller has read: the
//! protective MBR in block 0, the table's header, its partition entries and
//! the backup copy at the end of the disk.
//!
//! Nothing here reads a disk. [`Reader`] says which blocks it wants next,
//! the caller reads them and hands them over, and at the end it says which
//! copy of the table it used and why. The parts it is built from,
//! [`read_mbr`], [`Header::read`], [`check_entries`] and [`partitions`], can
//! also be used on their own. Every reader takes any bytes and returns
//! either what it read or an [`Error`]; nothing allocates or panics.
//!
//! What is checked: block 0's marker and which of its four records has
//! type 0xEE; each header's marker, revision, size, checksum, MyLBA and
//! AlternateLBA, its usable range, its entry size and where its entry
//! array is (the list is at [`Header::read`]); the entry array's checksum;
//! and that every used entry ends no earlier than it starts, lies in the
//! usable range and shares no block with another. What is deliberately
//! not checked, though the specification says something about it:
//!
//! - the header's reserved bytes at 20, and the rest of its block past the
//!   header, which UEFI 2.10, 5.3.2, says must be zero;
//! - attribute bits 3 to 47 of an entry, which 5.3.3, table 5.8, says must
//!   be zero;
//! - the protective record's boot indicator and CHS fields (5.2.3, table
//!   5.4), and the other three records beyond telling a protective MBR from
//!   a hybrid one: 5.2.3, table 5.3, says they must be zero, and only
//!   whether each is empty, a type or a size of zero, is looked at;
//! - where the entry array sits relative to the usable range, beyond not
//!   overlapping it: 5.3.1 puts the primary's array after its header and
//!   before the range, and the backup's after the range and before its
//!   header;
//! - the 16,384 bytes 5.3.1 says must be reserved for the entry array: a
//!   smaller array is read.
//!
//! The cost is linear in the bytes handed over except for the overlap
//! check in [`check_entries`], which compares every used entry with every
//! earlier one and re-reads those earlier entries from the array on each
//! pass: n(n - 1)/2 comparisons for n used entries. Measured once in a
//! release build with every entry used, 128 entries took 28 µs, 1,024
//! took 0.55 ms, 8,192 (a 1 MiB array) 26 ms and 16,384 (2 MiB) 117 ms;
//! a second measurement on a busy machine took about three times as
//! long. A
//! [`Reader`]'s limit on the array's size is what bounds it; see
//! [`Reader::new`].
//!
//! Everything comes from the UEFI Specification, version 2.10, chapter 5
//! ("GUID Partition Table (GPT) Disk Layout"), in the sections named at
//! each item, and the byte order of a GUID from its appendix A ("GUID and
//! Time Formats"). Writing or repairing a table is not done here.

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]
#![deny(
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unreachable,
    clippy::todo,
    clippy::unimplemented,
    clippy::panic_in_result_fn,
    clippy::unwrap_in_result,
    clippy::string_slice,
    clippy::fallible_impl_from
)]

use core::fmt;

#[cfg(test)]
mod tests;

/// Why a disk, a block or a table was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// A block size other than 512 or 4096 bytes.
    BlockSize,
    /// A disk of fewer than three blocks: no room for the MBR and two
    /// headers.
    DiskSize,
    /// Bytes handed over that are not the length asked for: a block that is
    /// not one block long, an MBR shorter than 512 bytes, or an entry array
    /// shorter than its header says.
    Length,
    /// Bytes handed to a [`Reader`] that has already finished.
    Finished,
    /// A header without the marker `EFI PART`.
    Signature,
    /// A header whose revision is not 1.x.
    Revision,
    /// A header size below 92 bytes or above the block size.
    HeaderSize,
    /// A header whose checksum does not match its bytes.
    HeaderChecksum,
    /// A header that says it is in a block other than the one it was read
    /// from.
    Misplaced,
    /// A header whose other copy is outside the disk, in its own block or
    /// in block 0, or a backup header whose other copy is not block 1 (an
    /// inference: UEFI 2.10, 5.3.1, says only that the backup's fields
    /// "would be reversed").
    Alternate,
    /// A usable range that ends before it starts, reaches outside the disk
    /// or takes in block 0 or either header.
    UsableRange,
    /// An entry size that is not 128 times a power of two.
    EntrySize,
    /// An entry array with no entries, or one that reaches outside the disk
    /// or into block 0, either header or the usable range.
    EntryArray,
    /// An entry array larger than the [`Reader`] was told to accept.
    ArrayTooLarge,
    /// An entry array whose checksum does not match its bytes.
    EntryChecksum,
    /// The partition at this index ends before it starts.
    Reversed(u32),
    /// The partition at this index reaches outside the usable range.
    Outside(u32),
    /// The partitions at these two indices share a block.
    Overlap(u32, u32),
    /// Both copies are sound on their own but describe different tables.
    CopiesDiffer,
}

/// The `N` bytes at `at`, or zeros past the end; callers read only inside
/// bytes whose length they have checked.
fn get<const N: usize>(bytes: &[u8], at: usize) -> [u8; N] {
    bytes
        .get(at..)
        .and_then(|rest| rest.first_chunk::<N>())
        .copied()
        .unwrap_or([0; N])
}

fn u16_at(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes(get(bytes, at))
}

fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(get(bytes, at))
}

fn u64_at(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(get(bytes, at))
}

// --- Checksum ---

/// The CRC-32 of each byte value on its own, eight steps of the reflected
/// polynomial 0xEDB88320, worked out when the library is compiled.
// The index stays below 256, the table's length; and in a constant an index
// out of range would stop the build, not panic at run time.
#[allow(clippy::indexing_slicing)]
const CRC_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut value: u32 = 0;
    while value < 256 {
        let mut crc = value;
        let mut step = 0;
        while step < 8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
            step += 1;
        }
        table[value as usize] = crc;
        value += 1;
    }
    table
};

/// Adds `bytes` to a CRC-32 in progress, a byte at a time through the
/// table. UEFI 2.10, 5.3.2, names the checksum only as "CRC32"; it is the
/// common one (ISO 3309, IEEE 802.3), reflected, polynomial 0x04C11DB7.
fn crc_update(crc: u32, bytes: &[u8]) -> u32 {
    bytes.iter().fold(crc, |crc, byte| {
        let index = usize::from((crc as u8) ^ byte);
        (crc >> 8) ^ CRC_TABLE.get(index).copied().unwrap_or(0)
    })
}

/// The CRC-32 of `bytes`, as the header and entry array checksums use it:
/// started at all ones and inverted at the end. Its check value, over the
/// ASCII digits `123456789`, is 0xCBF43926.
#[must_use]
pub fn crc32(bytes: &[u8]) -> u32 {
    !crc_update(!0, bytes)
}

// --- Identifiers ---

/// A GUID as the table stores it: 16 bytes, the first three fields
/// little-endian and the last eight bytes in order (UEFI 2.10, appendix A,
/// "EFI GUID Format"). Printed in the usual text form, upper case:
/// `C12A7328-F81F-11D2-BA4B-00A0C93EC93B`, whose bytes on disk are
/// `28 73 2A C1 1F F8 D2 11 BA 4B 00 A0 C9 3E C9 3B`.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Guid([u8; 16]);

impl Guid {
    /// The all-zero GUID, which marks an unused partition entry.
    pub const ZERO: Guid = Guid([0; 16]);

    /// The GUID with these 16 bytes as stored on disk.
    #[must_use]
    pub const fn from_bytes(bytes: [u8; 16]) -> Guid {
        Guid(bytes)
    }

    /// The GUID whose text form is `a-b-c-dddd-dddddddddddd`, with `d` the
    /// last eight bytes in text order.
    #[must_use]
    pub const fn from_fields(a: u32, b: u16, c: u16, d: [u8; 8]) -> Guid {
        let a = a.to_le_bytes();
        let b = b.to_le_bytes();
        let c = c.to_le_bytes();
        Guid([
            a[0], a[1], a[2], a[3], b[0], b[1], c[0], c[1], d[0], d[1], d[2], d[3], d[4], d[5],
            d[6], d[7],
        ])
    }

    /// The 16 bytes as stored on disk.
    #[must_use]
    pub const fn bytes(&self) -> [u8; 16] {
        self.0
    }

    /// The four fields of the text form.
    #[must_use]
    pub fn fields(&self) -> (u32, u16, u16, [u8; 8]) {
        (
            u32_at(&self.0, 0),
            u16_at(&self.0, 4),
            u16_at(&self.0, 6),
            get(&self.0, 8),
        )
    }

    /// Whether this is the all-zero GUID.
    #[must_use]
    pub fn is_zero(&self) -> bool {
        self.0 == [0; 16]
    }
}

impl fmt::Display for Guid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (a, b, c, d) = self.fields();
        write!(f, "{a:08X}-{b:04X}-{c:04X}-")?;
        for (i, byte) in d.iter().enumerate() {
            if i == 2 {
                f.write_str("-")?;
            }
            write!(f, "{byte:02X}")?;
        }
        Ok(())
    }
}

impl fmt::Debug for Guid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

/// Partition type GUIDs the specification defines (UEFI 2.10, 5.3.3,
/// table 5.7, "Defined GPT Partition Entry - Partition Type GUIDs").
pub mod types {
    use super::Guid;

    /// An unused entry.
    pub const UNUSED: Guid = Guid::ZERO;
    /// An EFI system partition: C12A7328-F81F-11D2-BA4B-00A0C93EC93B.
    pub const EFI_SYSTEM: Guid = Guid::from_fields(
        0xC12A_7328,
        0xF81F,
        0x11D2,
        [0xBA, 0x4B, 0x00, 0xA0, 0xC9, 0x3E, 0xC9, 0x3B],
    );
    /// A partition holding a legacy MBR:
    /// 024DEE41-33E7-11D3-9D69-0008C781F39F.
    pub const LEGACY_MBR: Guid = Guid::from_fields(
        0x024D_EE41,
        0x33E7,
        0x11D3,
        [0x9D, 0x69, 0x00, 0x08, 0xC7, 0x81, 0xF3, 0x9F],
    );
}

// --- The disk ---

/// The size of a logical block. The table's layout depends on it; these
/// two cover the disks in use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockSize {
    /// 512 bytes.
    B512,
    /// 4096 bytes.
    B4096,
}

impl BlockSize {
    /// The block size of `bytes` bytes.
    pub fn from_bytes(bytes: u64) -> Result<BlockSize, Error> {
        match bytes {
            512 => Ok(BlockSize::B512),
            4096 => Ok(BlockSize::B4096),
            _ => Err(Error::BlockSize),
        }
    }

    /// The size in bytes.
    #[must_use]
    pub const fn bytes(self) -> u64 {
        match self {
            BlockSize::B512 => 512,
            BlockSize::B4096 => 4096,
        }
    }
}

/// The disk a table is read from: its block size and how many blocks it
/// has, as the caller learnt them from the device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Disk {
    block_size: BlockSize,
    blocks: u64,
}

impl Disk {
    /// A disk of `blocks` blocks of `block_size`, at least three: the MBR
    /// and the two headers.
    pub fn new(block_size: BlockSize, blocks: u64) -> Result<Disk, Error> {
        if blocks < 3 {
            return Err(Error::DiskSize);
        }
        Ok(Disk { block_size, blocks })
    }

    /// The block size.
    #[must_use]
    pub const fn block_size(&self) -> BlockSize {
        self.block_size
    }

    /// The number of blocks.
    #[must_use]
    pub const fn blocks(&self) -> u64 {
        self.blocks
    }

    /// The last block, where the backup header belongs.
    #[must_use]
    pub const fn last(&self) -> u64 {
        self.blocks.saturating_sub(1)
    }
}

/// A run of blocks: `count` blocks from block `first`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Blocks {
    /// The first block.
    pub first: u64,
    /// How many blocks.
    pub count: u64,
}

impl Blocks {
    /// The block after the last one, if that is a number.
    fn end(&self) -> Option<u64> {
        self.first.checked_add(self.count)
    }

    /// Whether `block` is one of these.
    fn contains(&self, block: u64) -> bool {
        block >= self.first && self.end().is_none_or(|end| block < end)
    }

    /// The size in bytes of these blocks.
    #[must_use]
    pub fn bytes(&self, block_size: BlockSize) -> Option<u64> {
        self.count.checked_mul(block_size.bytes())
    }
}

/// Whether the inclusive ranges `a` to `b` and `c` to `d` share a number.
fn overlap(a: u64, b: u64, c: u64, d: u64) -> bool {
    a <= d && c <= b
}

// --- The protective MBR ---

/// The marker at bytes 510 and 511 of an MBR (UEFI 2.10, 5.2.1, table
/// 5.1, "Legacy MBR"), read little-endian.
const MBR_SIGNATURE: u16 = 0xAA55;
/// Where the four partition records start (table 5.1).
const MBR_RECORDS: usize = 446;
/// Where the disk signature is in a legacy MBR (table 5.1).
const MBR_DISK_SIGNATURE: usize = 440;
/// The type of the record that protects a GPT disk (UEFI 2.10, 5.2.3,
/// table 5.4, "Protective MBR Partition Record protecting the entire
/// disk").
pub const GPT_PROTECTIVE: u8 = 0xEE;

/// One 16-byte partition record of an MBR (UEFI 2.10, 5.2.1, table 5.2,
/// "Legacy MBR Partition Record").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MbrRecord {
    /// Byte 0: 0x80 for a bootable partition.
    pub boot_indicator: u8,
    /// Bytes 1 to 3: the start in cylinder, head and sector form.
    pub starting_chs: [u8; 3],
    /// Byte 4: the partition type; 0xEE protects a GPT disk.
    pub os_type: u8,
    /// Bytes 5 to 7: the end in cylinder, head and sector form.
    pub ending_chs: [u8; 3],
    /// Bytes 8 to 11: the first block.
    pub starting_lba: u32,
    /// Bytes 12 to 15: the number of blocks.
    pub size_in_lba: u32,
}

impl MbrRecord {
    fn read(bytes: &[u8]) -> MbrRecord {
        MbrRecord {
            boot_indicator: get::<1>(bytes, 0)[0],
            starting_chs: get(bytes, 1),
            os_type: get::<1>(bytes, 4)[0],
            ending_chs: get(bytes, 5),
            starting_lba: u32_at(bytes, 8),
            size_in_lba: u32_at(bytes, 12),
        }
    }

    /// Whether the record describes nothing: a type or a size of zero
    /// (UEFI 2.10, 5.2.1).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.os_type == 0 || self.size_in_lba == 0
    }

    /// Whether a protective record covers `disk` as UEFI 2.10, 5.2.3, table
    /// 5.4, says: from block 1 to the end, or 0xFFFFFFFF blocks when the
    /// disk is too large to say.
    #[must_use]
    pub fn covers(&self, disk: &Disk) -> bool {
        let size = u32::try_from(disk.last()).unwrap_or(u32::MAX);
        self.starting_lba == 1 && self.size_in_lba == size
    }
}

/// What block 0 holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mbr {
    /// A protective MBR (UEFI 2.10, 5.2.3): one record of type 0xEE, at
    /// `index`, and the other three empty. The disk has a GPT.
    Protective {
        /// The 0xEE record.
        record: MbrRecord,
        /// Which of the four it is.
        index: u8,
    },
    /// A record of type 0xEE, at `index`, beside others in use: a hybrid
    /// MBR, which the specification does not describe but some tools
    /// write. The disk has a GPT; the other records are a second, partial
    /// view of it.
    Hybrid {
        /// All four records.
        records: [MbrRecord; 4],
        /// Which one is the first of type 0xEE.
        index: u8,
    },
    /// An old-style MBR (UEFI 2.10, 5.2.1): the marker and no record of
    /// type 0xEE. The disk has no GPT.
    Legacy {
        /// All four records.
        records: [MbrRecord; 4],
        /// The disk signature at byte 440.
        signature: u32,
    },
    /// 512 zero bytes: a blank disk.
    Blank,
    /// No marker, and not blank.
    Unrecognised,
}

impl Mbr {
    /// Whether this MBR says the disk has a GPT.
    #[must_use]
    pub fn is_gpt(&self) -> bool {
        matches!(self, Mbr::Protective { .. } | Mbr::Hybrid { .. })
    }
}

/// Reads the MBR in the first 512 bytes of block 0 (UEFI 2.10, 5.2.1 and
/// 5.2.3; on a disk with larger blocks the rest of the block is not read).
pub fn read_mbr(block: &[u8]) -> Result<Mbr, Error> {
    let Some(mbr) = block.get(..512) else {
        return Err(Error::Length);
    };
    if u16_at(mbr, 510) != MBR_SIGNATURE {
        if mbr.iter().all(|b| *b == 0) {
            return Ok(Mbr::Blank);
        }
        return Ok(Mbr::Unrecognised);
    }
    let mut records = [MbrRecord::default(); 4];
    for (i, record) in records.iter_mut().enumerate() {
        let at = MBR_RECORDS.saturating_add(i.saturating_mul(16));
        *record = MbrRecord::read(mbr.get(at..).unwrap_or_default());
    }
    let protective = records.iter().position(|r| r.os_type == GPT_PROTECTIVE);
    let Some(index) = protective else {
        return Ok(Mbr::Legacy {
            records,
            signature: u32_at(mbr, MBR_DISK_SIGNATURE),
        });
    };
    let index_u8 = u8::try_from(index).unwrap_or(0);
    let others = records
        .iter()
        .enumerate()
        .any(|(i, r)| i != index && !r.is_empty());
    if others {
        return Ok(Mbr::Hybrid {
            records,
            index: index_u8,
        });
    }
    Ok(Mbr::Protective {
        record: records.get(index).copied().unwrap_or_default(),
        index: index_u8,
    })
}

// --- The header ---

/// The header's fields (UEFI 2.10, 5.3.2, table 5.5, "GPT Header"), by
/// byte offset.
mod at {
    pub const SIGNATURE: usize = 0; // 8 bytes, "EFI PART"
    pub const REVISION: usize = 8; // 4
    pub const HEADER_SIZE: usize = 12; // 4
    pub const HEADER_CRC: usize = 16; // 4
    // 20: 4 reserved bytes.
    pub const MY_LBA: usize = 24; // 8
    pub const ALTERNATE_LBA: usize = 32; // 8
    pub const FIRST_USABLE: usize = 40; // 8
    pub const LAST_USABLE: usize = 48; // 8
    pub const DISK_GUID: usize = 56; // 16
    pub const ENTRIES_LBA: usize = 72; // 8
    pub const ENTRY_COUNT: usize = 80; // 4
    pub const ENTRY_SIZE: usize = 84; // 4
    pub const ENTRIES_CRC: usize = 88; // 4
}

/// The header's marker (table 5.5).
pub const SIGNATURE: [u8; 8] = *b"EFI PART";
/// The revision the specification defines, 1.0 (table 5.5).
pub const REVISION_1_0: u32 = 0x0001_0000;
/// The smallest header size (table 5.5): the fields up to byte 92.
pub const MIN_HEADER_SIZE: u32 = 92;
/// The smallest entry size (table 5.5); any other is this times a power of
/// two.
pub const MIN_ENTRY_SIZE: u32 = 128;

/// A GPT header that has passed every check: its marker, revision, size and
/// checksum, that it is where it says, and that the blocks it names are on
/// the disk and do not run into each other.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    revision: u32,
    header_size: u32,
    header_crc: u32,
    my_lba: u64,
    alternate_lba: u64,
    first_usable: u64,
    last_usable: u64,
    disk_guid: Guid,
    entries_lba: u64,
    entry_count: u32,
    entry_size: u32,
    entries_crc: u32,
    entry_blocks: u64,
}

impl Header {
    /// Reads and checks the header in `block`, one block of `disk` read
    /// from block `at`: 1 for the primary copy, any other for the backup
    /// (UEFI 2.10, 5.3.2). The checks, in order:
    ///
    /// - `block` is one block long;
    /// - the marker is `EFI PART` and the revision 1.x;
    /// - the header size is at least 92 and at most the block size;
    /// - the CRC-32 of that many bytes, with the checksum field taken as
    ///   zero, is the checksum;
    /// - MyLBA is `at`;
    /// - AlternateLBA is on the disk and is neither 0 nor `at`, and is 1 for
    ///   a backup header (5.3.1 does not say this outright, only that the
    ///   backup's fields are the primary's reversed; 1 is inferred from
    ///   that);
    /// - the usable range starts no later than it ends, is on the disk and
    ///   does not take in block 0 or either header;
    /// - the entry size is 128 times a power of two;
    /// - there is at least one entry, and the array's blocks are on the
    ///   disk and do not take in block 0, either header or the usable range.
    ///
    /// The four reserved bytes at 20 and the rest of the block past the
    /// header are not checked.
    pub fn read(block: &[u8], disk: &Disk, at: u64) -> Result<Header, Error> {
        let block_bytes = disk.block_size().bytes();
        if u64::try_from(block.len()) != Ok(block_bytes) {
            return Err(Error::Length);
        }
        if get::<8>(block, at::SIGNATURE) != SIGNATURE {
            return Err(Error::Signature);
        }
        let revision = u32_at(block, at::REVISION);
        if revision >> 16 != REVISION_1_0 >> 16 {
            return Err(Error::Revision);
        }
        let header_size = u32_at(block, at::HEADER_SIZE);
        if header_size < MIN_HEADER_SIZE || u64::from(header_size) > block_bytes {
            return Err(Error::HeaderSize);
        }
        let header_crc = u32_at(block, at::HEADER_CRC);
        let size = usize::try_from(header_size).map_err(|_| Error::HeaderSize)?;
        let before = block.get(..at::HEADER_CRC).ok_or(Error::Length)?;
        let after = block
            .get(at::HEADER_CRC.saturating_add(4)..size)
            .ok_or(Error::Length)?;
        let crc = !crc_update(crc_update(crc_update(!0, before), &[0; 4]), after);
        if crc != header_crc {
            return Err(Error::HeaderChecksum);
        }
        let header = Header {
            revision,
            header_size,
            header_crc,
            my_lba: u64_at(block, at::MY_LBA),
            alternate_lba: u64_at(block, at::ALTERNATE_LBA),
            first_usable: u64_at(block, at::FIRST_USABLE),
            last_usable: u64_at(block, at::LAST_USABLE),
            disk_guid: Guid(get(block, at::DISK_GUID)),
            entries_lba: u64_at(block, at::ENTRIES_LBA),
            entry_count: u32_at(block, at::ENTRY_COUNT),
            entry_size: u32_at(block, at::ENTRY_SIZE),
            entries_crc: u32_at(block, at::ENTRIES_CRC),
            entry_blocks: 0,
        };
        header.check(disk, at)
    }

    /// The checks on where things are, after the bytes have been read.
    fn check(mut self, disk: &Disk, at: u64) -> Result<Header, Error> {
        if self.my_lba != at {
            return Err(Error::Misplaced);
        }
        let other = self.alternate_lba;
        // A backup's AlternateLBA must be 1: inferred from 5.3.1 saying the
        // backup's fields are the primary's reversed, not stated there.
        let backup = at != 1;
        if other >= disk.blocks() || other == 0 || other == at || (backup && other != 1) {
            return Err(Error::Alternate);
        }
        let usable = (self.first_usable, self.last_usable);
        if usable.0 > usable.1
            || usable.1 >= disk.blocks()
            || [0, at, other]
                .iter()
                .any(|b| overlap(usable.0, usable.1, *b, *b))
        {
            return Err(Error::UsableRange);
        }
        if self.entry_size < MIN_ENTRY_SIZE || !self.entry_size.is_power_of_two() {
            return Err(Error::EntrySize);
        }
        let bytes = u64::from(self.entry_count)
            .checked_mul(u64::from(self.entry_size))
            .ok_or(Error::EntryArray)?;
        let block_bytes = disk.block_size().bytes();
        let count = bytes.div_ceil(block_bytes);
        let array = Blocks {
            first: self.entries_lba,
            count,
        };
        let last = array.end().and_then(|end| end.checked_sub(1));
        let Some(last) = last.filter(|_| count != 0) else {
            return Err(Error::EntryArray);
        };
        if last >= disk.blocks()
            || [0, at, other].iter().any(|b| array.contains(*b))
            || overlap(array.first, last, usable.0, usable.1)
        {
            return Err(Error::EntryArray);
        }
        self.entry_blocks = count;
        Ok(self)
    }

    /// The revision, 0x00010000 for 1.0.
    #[must_use]
    pub const fn revision(&self) -> u32 {
        self.revision
    }

    /// The header's size in bytes.
    #[must_use]
    pub const fn header_size(&self) -> u32 {
        self.header_size
    }

    /// The header's checksum.
    #[must_use]
    pub const fn header_crc(&self) -> u32 {
        self.header_crc
    }

    /// The block this header is in (MyLBA).
    #[must_use]
    pub const fn my_lba(&self) -> u64 {
        self.my_lba
    }

    /// The block the other copy's header is in (AlternateLBA).
    #[must_use]
    pub const fn alternate_lba(&self) -> u64 {
        self.alternate_lba
    }

    /// The blocks partitions may use (FirstUsableLBA to LastUsableLBA).
    #[must_use]
    pub const fn usable(&self) -> (u64, u64) {
        (self.first_usable, self.last_usable)
    }

    /// The disk's identifier.
    #[must_use]
    pub const fn disk_guid(&self) -> Guid {
        self.disk_guid
    }

    /// The number of partition entries.
    #[must_use]
    pub const fn entry_count(&self) -> u32 {
        self.entry_count
    }

    /// The size of one entry in bytes.
    #[must_use]
    pub const fn entry_size(&self) -> u32 {
        self.entry_size
    }

    /// The checksum of the entry array.
    #[must_use]
    pub const fn entries_crc(&self) -> u32 {
        self.entries_crc
    }

    /// The size of the entry array in bytes: entries times their size.
    #[must_use]
    pub const fn entry_bytes(&self) -> u64 {
        // At most (2^32 - 1)^2, which fits.
        (self.entry_count as u64).saturating_mul(self.entry_size as u64)
    }

    /// The blocks the entry array is in, from PartitionEntryLBA: the ones
    /// to read next.
    #[must_use]
    pub const fn entry_blocks(&self) -> Blocks {
        Blocks {
            first: self.entries_lba,
            count: self.entry_blocks,
        }
    }
}

// --- The partition entries ---

/// A partition entry's fields (UEFI 2.10, 5.3.3, table 5.6, "GPT Partition
/// Entry"), by byte offset.
mod entry {
    pub const TYPE: usize = 0; // 16 bytes
    pub const UNIQUE: usize = 16; // 16
    pub const FIRST: usize = 32; // 8
    pub const LAST: usize = 40; // 8, inclusive
    pub const ATTRIBUTES: usize = 48; // 8
    pub const NAME: usize = 56; // 72: 36 UTF-16 code units
    pub const NAME_UNITS: usize = 36;
    pub const END: usize = 128; // the rest, to the entry size, is reserved
}

/// A partition entry's attributes (UEFI 2.10, 5.3.3, table 5.8, "Defined
/// GPT Partition Entry - Attributes").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Attributes(pub u64);

impl Attributes {
    /// Bit 0: the platform needs this partition to work.
    #[must_use]
    pub const fn required(self) -> bool {
        self.0 & 1 != 0
    }

    /// Bit 1: firmware should not make block I/O for this partition.
    #[must_use]
    pub const fn no_block_io(self) -> bool {
        self.0 & 1 << 1 != 0
    }

    /// Bit 2: legacy BIOS bootable.
    #[must_use]
    pub const fn legacy_bios_bootable(self) -> bool {
        self.0 & 1 << 2 != 0
    }

    /// Bits 48 to 63, whose meaning depends on the partition type.
    #[must_use]
    pub const fn type_specific(self) -> u16 {
        (self.0 >> 48) as u16
    }
}

/// A partition's name: 36 UTF-16 code units, ended early by a zero.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Name([u16; entry::NAME_UNITS]);

impl Name {
    /// The code units before the first zero.
    #[must_use]
    pub fn units(&self) -> &[u16] {
        let len = self.0.iter().position(|u| *u == 0).unwrap_or(self.0.len());
        self.0.get(..len).unwrap_or_default()
    }

    /// The characters, with U+FFFD for a code unit that is half of a pair
    /// on its own.
    pub fn chars(&self) -> impl Iterator<Item = char> + '_ {
        char::decode_utf16(self.units().iter().copied())
            .map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER))
    }
}

impl fmt::Display for Name {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.chars().try_for_each(|c| fmt::Write::write_char(f, c))
    }
}

impl fmt::Debug for Name {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "\"{self}\"")
    }
}

/// A partition entry in use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Partition {
    /// Its index in the entry array, from 0.
    pub index: u32,
    /// What it holds (see [`types`]).
    pub type_guid: Guid,
    /// Its own identifier.
    pub unique_guid: Guid,
    /// Its first block.
    pub first: u64,
    /// Its last block, which it includes.
    pub last: u64,
    /// Its attributes.
    pub attributes: Attributes,
    /// Its name.
    pub name: Name,
}

impl Partition {
    /// Reads the entry at `index` from its first 128 bytes, or `None` if its
    /// type is zero: an unused entry.
    fn read(index: u32, bytes: &[u8]) -> Option<Partition> {
        let type_guid = Guid(get(bytes, entry::TYPE));
        if type_guid.is_zero() {
            return None;
        }
        let mut name = [0u16; entry::NAME_UNITS];
        for (i, unit) in name.iter_mut().enumerate() {
            *unit = u16_at(bytes, entry::NAME.saturating_add(i.saturating_mul(2)));
        }
        Some(Partition {
            index,
            type_guid,
            unique_guid: Guid(get(bytes, entry::UNIQUE)),
            first: u64_at(bytes, entry::FIRST),
            last: u64_at(bytes, entry::LAST),
            attributes: Attributes(u64_at(bytes, entry::ATTRIBUTES)),
            name: Name(name),
        })
    }

    /// The number of blocks, or `None` if it ends before it starts or
    /// covers every block number.
    #[must_use]
    pub fn blocks(&self) -> Option<u64> {
        self.last.checked_sub(self.first)?.checked_add(1)
    }
}

/// The used entries of an entry array, in order; made by [`partitions`].
#[derive(Debug, Clone)]
pub struct Partitions<'a> {
    array: &'a [u8],
    size: usize,
    count: u32,
    index: u32,
}

impl Iterator for Partitions<'_> {
    type Item = Partition;

    fn next(&mut self) -> Option<Partition> {
        while self.index < self.count {
            let index = self.index;
            self.index = index.saturating_add(1);
            let at = usize::try_from(index).ok()?.checked_mul(self.size)?;
            let bytes = self.array.get(at..)?.get(..entry::END)?;
            if let Some(partition) = Partition::read(index, bytes) {
                return Some(partition);
            }
        }
        None
    }
}

/// The used entries in `array`, the bytes of the blocks
/// [`Header::entry_blocks`] names, skipping unused ones. Stops at the
/// header's entry count or at the end of `array`, whichever is first. Does
/// no checking: call [`check_entries`] first (a [`Reader`] has).
#[must_use]
pub fn partitions<'a>(header: &Header, array: &'a [u8]) -> Partitions<'a> {
    Partitions {
        array,
        size: usize::try_from(header.entry_size).unwrap_or(usize::MAX),
        count: header.entry_count,
        index: 0,
    }
}

/// Checks the entry array in `array`, the bytes of the blocks
/// [`Header::entry_blocks`] names (UEFI 2.10, 5.3.2 and 5.3.3): that it
/// holds every entry, that the CRC-32 of the entries is the header's, and
/// that every used entry starts no later than it ends, lies in the usable
/// range and shares no block with another.
///
/// The overlap check compares every pair of used entries, so its cost is
/// quadratic in their number: n(n - 1)/2 comparisons for n used entries,
/// with n at most the array's length over 128. Each used entry starts a
/// pass that reads the array again from its first entry up to that one,
/// decoding every earlier entry, used or not, so the bytes read grow with
/// the square of the array's length too. Measured once in a release build
/// with every entry used: 128 entries 28 µs, 1,024 entries 0.55 ms, 8,192
/// entries (a 1 MiB array) 26 ms, 16,384 entries (2 MiB) 117 ms; about
/// three times as long on a busy machine. Nothing
/// here limits the array's size, which is what the header says; a caller
/// should bound it first ([`Header::entry_bytes`]), as a [`Reader`] does
/// with its limit: 16 KiB holds the usual 128 entries, and about 1 MiB is
/// a sensible upper bound.
pub fn check_entries(header: &Header, array: &[u8]) -> Result<(), Error> {
    let bytes = usize::try_from(header.entry_bytes()).map_err(|_| Error::Length)?;
    let array = array.get(..bytes).ok_or(Error::Length)?;
    if crc32(array) != header.entries_crc {
        return Err(Error::EntryChecksum);
    }
    let (first_usable, last_usable) = header.usable();
    for (n, p) in partitions(header, array).enumerate() {
        if p.first > p.last {
            return Err(Error::Reversed(p.index));
        }
        if p.first < first_usable || p.last > last_usable {
            return Err(Error::Outside(p.index));
        }
        if let Some(q) = partitions(header, array)
            .take(n)
            .find(|q| overlap(q.first, q.last, p.first, p.last))
        {
            return Err(Error::Overlap(q.index, p.index));
        }
    }
    Ok(())
}

// --- Reading both copies ---

/// Which copy of the table was used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TableCopy {
    /// The primary copy, header in block 1.
    Primary,
    /// The backup copy, header where the primary's AlternateLBA says or in
    /// the last block.
    Backup,
}

/// A table that was read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Table {
    /// What block 0 holds: a protective or hybrid MBR.
    pub mbr: Mbr,
    /// The header of the copy used.
    pub header: Header,
    /// Which copy was used: the primary unless it was damaged.
    pub copy: TableCopy,
    /// What was wrong with the primary copy, if anything; when this is an
    /// error the backup was used.
    pub primary: Result<(), Error>,
    /// What was wrong with the backup copy, if anything, including
    /// [`Error::CopiesDiffer`] when both are sound but differ.
    pub backup: Result<(), Error>,
    /// The block whose backup header `backup` describes: where a sound
    /// primary's AlternateLBA says, or the last block of the disk.
    pub backup_lba: u64,
    /// When a sound primary's AlternateLBA names a block other than the
    /// last and the copy found there could not be used: that block and
    /// why. The last block was then tried too, and `backup` and
    /// `backup_lba` describe that.
    pub alternate: Option<(u64, Error)>,
}

impl Table {
    /// The used entries in `array`, the bytes last handed to the
    /// [`Reader`]: the used copy's entry array.
    #[must_use]
    pub fn partitions<'a>(&self, array: &'a [u8]) -> Partitions<'a> {
        partitions(&self.header, array)
    }
}

/// What a [`Reader`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Block 0 does not say the disk has a GPT; nothing more was read.
    NotGpt(Mbr),
    /// A table, from one copy or the other.
    Found(Table),
    /// Both copies are damaged, for these reasons.
    Damaged {
        /// What block 0 holds.
        mbr: Mbr,
        /// What is wrong with the primary copy.
        primary: Error,
        /// What is wrong with the backup copy.
        backup: Error,
        /// The block whose backup header `backup` describes, as in
        /// [`Table::backup_lba`].
        backup_lba: u64,
        /// The copy given up on where the primary's AlternateLBA says, as
        /// in [`Table::alternate`].
        alternate: Option<(u64, Error)>,
    },
}

/// What a [`Reader`] wants next.
// A finished step holds the whole outcome, at least 224 bytes, against 16
// for a read; a step is made at most nine times a reading, and boxing the
// outcome would need an allocator, which the library does not use.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// Read these blocks and hand all their bytes to [`Reader::give`].
    Read(Blocks),
    /// Finished.
    Done(Outcome),
}

/// Where the backup is being looked for: the block of its header, and the
/// copy given up on where the primary's AlternateLBA said, if any.
#[derive(Debug, Clone, Copy)]
struct Search {
    lba: u64,
    alternate: Option<(u64, Error)>,
}

#[derive(Debug, Clone, Copy)]
enum Stage {
    Mbr,
    PrimaryHeader(Mbr),
    BackupHeader(Mbr, Result<Header, Error>, Search),
    BackupArray(Mbr, Result<Header, Error>, Search, Header),
    PrimaryArray(Mbr, Header, Search, Result<Header, Error>),
    BackupArrayAgain(Mbr, Error, Search, Header),
    Done(Outcome),
}

/// Reads a GPT from a disk, one run of blocks at a time, without reading
/// anything itself (UEFI 2.10, 5.3.2, on checking the header and using the
/// backup when the primary is damaged).
///
/// The order is: block 0; the primary header in block 1; the backup
/// header and its entry array; the primary's entry array. The backup is
/// looked for first where a sound primary's AlternateLBA says, which finds
/// it on a disk grown after the table was written. If the primary header
/// is damaged, or the copy where it says cannot be used (its header or its
/// array fails) and that is not the last block, the last block is tried,
/// header and array: 5.3.1 says the backup header must be in the last
/// block, and 5.3.2 that software must look there when the primary is
/// corrupt.
/// The primary is used if it is sound, the backup if not.
///
/// The backup's array is checked before the primary's so that, when the
/// primary is used, the bytes last handed over are its array; when the
/// primary's array turns out damaged, the backup's array is asked for a
/// second time for the same reason. So one buffer as large as the largest
/// array is enough, and after [`Outcome::Found`] it holds the used copy's
/// entries.
///
/// At most eight runs are asked for before [`Step::Done`]: block 0, block
/// 1, the header where the primary says and its array, the header in the
/// last block and its array, the primary's array, and the last block's
/// array again.
#[derive(Debug, Clone, Copy)]
pub struct Reader {
    disk: Disk,
    limit: u64,
    stage: Stage,
}

impl Reader {
    /// A reader for `disk` that accepts entry arrays of at most `limit`
    /// bytes, counted in whole blocks: the size of the caller's buffer.
    /// 16384 holds the usual array of 128 entries of 128 bytes.
    ///
    /// The limit also bounds the time [`check_entries`] takes, which grows
    /// with the square of the array's size: measured once in a release
    /// build with every entry used, a 16 KiB array took 28 µs, 128 KiB
    /// 0.55 ms, 1 MiB 26 ms and 2 MiB 117 ms (about three times as long
    /// on a busy machine), and one reading checks at most four
    /// arrays (see [`Reader`]). Use 16384 unless the disks to be read need more, and
    /// not much more than 1 MiB (1048576).
    #[must_use]
    pub fn new(disk: Disk, limit: u64) -> Reader {
        Reader {
            disk,
            limit,
            stage: Stage::Mbr,
        }
    }

    /// What the reader wants next.
    #[must_use]
    pub fn step(&self) -> Step {
        let one = |first| Step::Read(Blocks { first, count: 1 });
        match self.stage {
            Stage::Mbr => one(0),
            Stage::PrimaryHeader(_) => one(1),
            Stage::BackupHeader(_, _, search) => one(search.lba),
            Stage::BackupArray(_, _, _, header)
            | Stage::PrimaryArray(_, header, _, _)
            | Stage::BackupArrayAgain(_, _, _, header) => Step::Read(header.entry_blocks()),
            Stage::Done(outcome) => Step::Done(outcome),
        }
    }

    /// Takes the bytes of the blocks [`Reader::step`] asked for, all of
    /// them and nothing more, and says what it wants next. Refuses bytes of
    /// the wrong length, or any once it has finished, and is then
    /// unchanged; damage on the disk is not an error here but part of the
    /// outcome.
    pub fn give(&mut self, data: &[u8]) -> Result<Step, Error> {
        let Step::Read(wanted) = self.step() else {
            return Err(Error::Finished);
        };
        let length = wanted.bytes(self.disk.block_size());
        if length.is_none() || u64::try_from(data.len()).ok() != length {
            return Err(Error::Length);
        }
        self.stage = match self.stage {
            Stage::Mbr => {
                let mbr = read_mbr(data)?;
                if mbr.is_gpt() {
                    Stage::PrimaryHeader(mbr)
                } else {
                    Stage::Done(Outcome::NotGpt(mbr))
                }
            }
            Stage::PrimaryHeader(mbr) => {
                let primary = self.header(data, 1);
                // Where a sound primary says, or the last block.
                let lba = primary.map_or(self.disk.last(), |p| p.alternate_lba);
                let search = Search {
                    lba,
                    alternate: None,
                };
                Stage::BackupHeader(mbr, primary, search)
            }
            Stage::BackupHeader(mbr, primary, search) => match self.header(data, search.lba) {
                Ok(backup) => Stage::BackupArray(mbr, primary, search, backup),
                Err(error) => self.unusable(mbr, primary, search, error),
            },
            Stage::BackupArray(mbr, primary, search, backup) => {
                match (primary, check_entries(&backup, data)) {
                    (Ok(primary), Ok(())) => Stage::PrimaryArray(mbr, primary, search, Ok(backup)),
                    (Err(primary), Ok(())) => found_backup(mbr, backup, Err(primary), search),
                    (primary, Err(error)) => self.unusable(mbr, primary, search, error),
                }
            }
            Stage::PrimaryArray(mbr, primary, search, backup) => {
                match (check_entries(&primary, data), backup) {
                    (Ok(()), backup) => Stage::Done(Outcome::Found(Table {
                        mbr,
                        header: primary,
                        copy: TableCopy::Primary,
                        primary: Ok(()),
                        backup: backup.and_then(|backup| agree(&primary, &backup)),
                        backup_lba: search.lba,
                        alternate: search.alternate,
                    })),
                    (Err(primary), Ok(backup)) => {
                        Stage::BackupArrayAgain(mbr, primary, search, backup)
                    }
                    (Err(primary), Err(backup)) => damaged(mbr, primary, backup, search),
                }
            }
            Stage::BackupArrayAgain(mbr, primary, search, backup) => {
                match check_entries(&backup, data) {
                    Ok(()) => found_backup(mbr, backup, Err(primary), search),
                    Err(again) => damaged(mbr, primary, again, search),
                }
            }
            Stage::Done(_) => return Err(Error::Finished),
        };
        Ok(self.step())
    }

    /// What follows a backup copy that cannot be used, for `error`, with
    /// its header in `search.lba`: the last block, if that was not it;
    /// otherwise the primary's array, or the end if the primary header is
    /// damaged too. The last block is tried at most once, as only the first
    /// block looked in can be another.
    fn unusable(
        &self,
        mbr: Mbr,
        primary: Result<Header, Error>,
        search: Search,
        error: Error,
    ) -> Stage {
        let last = self.disk.last();
        if search.lba != last {
            let search = Search {
                lba: last,
                alternate: Some((search.lba, error)),
            };
            return Stage::BackupHeader(mbr, primary, search);
        }
        match primary {
            Ok(primary) => Stage::PrimaryArray(mbr, primary, search, Err(error)),
            Err(primary) => damaged(mbr, primary, error, search),
        }
    }

    /// Reads a header and checks its array fits the caller's buffer.
    fn header(&self, data: &[u8], at: u64) -> Result<Header, Error> {
        let header = Header::read(data, &self.disk, at)?;
        match header.entry_blocks().bytes(self.disk.block_size()) {
            Some(bytes) if bytes <= self.limit => Ok(header),
            _ => Err(Error::ArrayTooLarge),
        }
    }
}

fn found_backup(mbr: Mbr, header: Header, primary: Result<(), Error>, search: Search) -> Stage {
    Stage::Done(Outcome::Found(Table {
        mbr,
        header,
        copy: TableCopy::Backup,
        primary,
        backup: Ok(()),
        backup_lba: search.lba,
        alternate: search.alternate,
    }))
}

fn damaged(mbr: Mbr, primary: Error, backup: Error, search: Search) -> Stage {
    Stage::Done(Outcome::Damaged {
        mbr,
        primary,
        backup,
        backup_lba: search.lba,
        alternate: search.alternate,
    })
}

/// Whether two sound copies describe the same table (UEFI 2.10, 5.3.2):
/// each names the other, and they agree on the disk, the usable range and
/// the entries. Their own positions and checksums differ by design.
fn agree(primary: &Header, backup: &Header) -> Result<(), Error> {
    let same = primary.alternate_lba == backup.my_lba
        && backup.alternate_lba == primary.my_lba
        && primary.disk_guid == backup.disk_guid
        && primary.usable() == backup.usable()
        && primary.entry_count == backup.entry_count
        && primary.entry_size == backup.entry_size
        && primary.entries_crc == backup.entries_crc;
    if same {
        Ok(())
    } else {
        Err(Error::CopiesDiffer)
    }
}
