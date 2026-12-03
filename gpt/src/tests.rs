//! Tests for the GPT reader. Layouts are written out byte by byte at the
//! offsets of the UEFI Specification, version 2.10, chapter 5, with the
//! table named beside each, so a test failing means the library and the
//! specification disagree, not that two copies of the same code do. The
//! checksum is tested against published check values first, and the
//! tables built here are then sealed with it. Two real tables made by
//! util-linux `sfdisk` are read at the end (`gpt/tests/data/sfdisk.md`).

// Tests index and add freely; the crate's lints are for the library itself.
#![allow(
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic
)]

use super::*;

// --- Building blocks by hand ---

fn put(bytes: &mut [u8], at: usize, value: &[u8]) {
    bytes[at..at + value.len()].copy_from_slice(value);
}

fn put_u32(bytes: &mut [u8], at: usize, value: u32) {
    put(bytes, at, &value.to_le_bytes());
}

fn put_u64(bytes: &mut [u8], at: usize, value: u64) {
    put(bytes, at, &value.to_le_bytes());
}

const DISK_GUID: Guid = Guid::from_fields(
    0x0102_0304,
    0x0506,
    0x0708,
    [0x09, 0x0A, 0x0B, 0x0C, 0x0D, 0x0E, 0x0F, 0x10],
);

/// The fields of a header, to be written at the offsets of UEFI 2.10,
/// 5.3.2, table 5.5.
#[derive(Clone, Copy)]
struct Fields {
    revision: u32,
    header_size: u32,
    my_lba: u64,
    alternate_lba: u64,
    first_usable: u64,
    last_usable: u64,
    entries_lba: u64,
    entry_count: u32,
    entry_size: u32,
    entries_crc: u32,
}

/// The primary header of the usual layout on a 2048-block disk of 512-byte
/// blocks (UEFI 2.10, 5.3.1): MBR in 0, header in 1, 128 entries of 128
/// bytes (16 KiB, 32 blocks) in 2 to 33, usable 34 to 2014, the backup's
/// array in 2015 to 2046 and its header in 2047.
fn fields_512() -> Fields {
    Fields {
        revision: 0x0001_0000,
        header_size: 92,
        my_lba: 1,
        alternate_lba: 2047,
        first_usable: 34,
        last_usable: 2014,
        entries_lba: 2,
        entry_count: 128,
        entry_size: 128,
        entries_crc: 0,
    }
}

fn disk_512() -> Disk {
    Disk::new(BlockSize::B512, 2048).unwrap()
}

/// A header block, table 5.5: "EFI PART" at 0, revision at 8, header size
/// at 12, its CRC-32 at 16, 4 reserved bytes at 20, MyLBA at 24,
/// AlternateLBA at 32, FirstUsableLBA at 40, LastUsableLBA at 48, DiskGUID
/// at 56, PartitionEntryLBA at 72, NumberOfPartitionEntries at 80,
/// SizeOfPartitionEntry at 84, PartitionEntryArrayCRC32 at 88; zeros to the
/// end of the block. Sealed: the checksum is filled in.
fn header_block(f: &Fields, block: usize) -> Vec<u8> {
    let mut h = vec![0u8; block];
    put(&mut h, 0, b"EFI PART");
    put_u32(&mut h, 8, f.revision);
    put_u32(&mut h, 12, f.header_size);
    put_u64(&mut h, 24, f.my_lba);
    put_u64(&mut h, 32, f.alternate_lba);
    put_u64(&mut h, 40, f.first_usable);
    put_u64(&mut h, 48, f.last_usable);
    put(&mut h, 56, &DISK_GUID.bytes());
    put_u64(&mut h, 72, f.entries_lba);
    put_u32(&mut h, 80, f.entry_count);
    put_u32(&mut h, 84, f.entry_size);
    put_u32(&mut h, 88, f.entries_crc);
    seal(&mut h);
    h
}

/// Fills in the header checksum: the CRC-32 of the header's bytes, as
/// many as its size field says (capped at the block), with the checksum
/// field zero (5.3.2).
fn seal(h: &mut [u8]) {
    let size = (u32::from_le_bytes(h[12..16].try_into().unwrap()) as usize).min(h.len());
    put_u32(h, 16, 0);
    let crc = crc32(&h[..size]);
    put_u32(h, 16, crc);
}

fn read(f: &Fields) -> Result<Header, Error> {
    Header::read(&header_block(f, 512), &disk_512(), f.my_lba)
}

/// A partition entry, table 5.6: type GUID at 0, unique GUID at 16,
/// StartingLBA at 32, EndingLBA at 40, attributes at 48, the name as 36
/// UTF-16LE code units at 56; reserved to the entry size.
fn entry(kind: Guid, unique: u8, first: u64, last: u64, attributes: u64, name: &str) -> [u8; 128] {
    let mut e = [0u8; 128];
    put(&mut e, 0, &kind.bytes());
    put(&mut e, 16, &[unique; 16]);
    put_u64(&mut e, 32, first);
    put_u64(&mut e, 40, last);
    put_u64(&mut e, 48, attributes);
    for (i, unit) in name.encode_utf16().enumerate() {
        put(&mut e, 56 + 2 * i, &unit.to_le_bytes());
    }
    e
}

/// An entry array of `count` entries of `size` bytes with `entries` at
/// the start, the rest zero.
fn array(count: usize, size: usize, entries: &[[u8; 128]]) -> Vec<u8> {
    let mut a = vec![0u8; count * size];
    for (i, e) in entries.iter().enumerate() {
        put(&mut a, i * size, e);
    }
    a
}

fn checked_header(f: Fields, entries: &[u8]) -> Header {
    let f = Fields {
        entries_crc: crc32(&entries[..f.entry_count as usize * f.entry_size as usize]),
        ..f
    };
    read(&f).unwrap()
}

/// A whole disk image: protective MBR, both headers and both arrays, for
/// `entries` in an array of `count` entries of 128 bytes, laid out as
/// UEFI 2.10, 5.3.1 shows.
struct Image {
    bytes: Vec<u8>,
    block: usize,
    blocks: u64,
    array_blocks: u64,
}

impl Image {
    fn new(block: usize, blocks: u64, count: u32, entries: &[[u8; 128]]) -> Image {
        let mut bytes = vec![0u8; block * blocks as usize];
        // Protective MBR, UEFI 2.10, 5.2.3, tables 5.3 and 5.4: one record
        // at 446, type 0xEE at its byte 4, StartingLBA 1 at its byte 8,
        // SizeInLBA (the disk less one) at its byte 12; 0x55 0xAA at 510.
        bytes[446 + 4] = 0xEE;
        put_u32(&mut bytes, 446 + 8, 1);
        put_u32(&mut bytes, 446 + 12, (blocks - 1) as u32);
        put(&mut bytes, 510, &[0x55, 0xAA]);
        let a = array(count as usize, 128, entries);
        let array_blocks = (a.len() as u64).div_ceil(block as u64);
        let last = blocks - 1;
        let backup_array = last - array_blocks;
        let primary = Fields {
            revision: 0x0001_0000,
            header_size: 92,
            my_lba: 1,
            alternate_lba: last,
            first_usable: 2 + array_blocks,
            last_usable: backup_array - 1,
            entries_lba: 2,
            entry_count: count,
            entry_size: 128,
            entries_crc: crc32(&a),
        };
        let backup = Fields {
            my_lba: last,
            alternate_lba: 1,
            entries_lba: backup_array,
            ..primary
        };
        let mut image = Image {
            bytes,
            block,
            blocks,
            array_blocks,
        };
        image.write_block(1, &header_block(&primary, block));
        image.write_block(last, &header_block(&backup, block));
        let at = 2 * block;
        put(&mut image.bytes, at, &a);
        let at = backup_array as usize * block;
        put(&mut image.bytes, at, &a);
        image
    }

    fn disk(&self) -> Disk {
        let size = BlockSize::from_bytes(self.block as u64).unwrap();
        Disk::new(size, self.blocks).unwrap()
    }

    fn write_block(&mut self, lba: u64, data: &[u8]) {
        let at = lba as usize * self.block;
        put(&mut self.bytes, at, data);
    }

    fn block_mut(&mut self, lba: u64) -> &mut [u8] {
        let at = lba as usize * self.block;
        &mut self.bytes[at..at + self.block]
    }

    fn primary_array_at(&self) -> usize {
        2 * self.block
    }

    fn backup_array_at(&self) -> usize {
        (self.blocks - 1 - self.array_blocks) as usize * self.block
    }

    fn last(&self) -> u64 {
        self.blocks - 1
    }
}

/// Drives a reader over an image, as a caller would: one buffer, filled
/// with whatever is asked for. Returns the outcome, the runs asked for and
/// the buffer's last contents.
fn drive(image: &Image, limit: u64) -> (Outcome, Vec<Blocks>, Vec<u8>) {
    let mut reader = Reader::new(image.disk(), limit);
    let mut asked = Vec::new();
    let mut buffer = Vec::new();
    let mut step = reader.step();
    // Eight runs and then the outcome.
    for _ in 0..9 {
        match step {
            Step::Done(outcome) => return (outcome, asked, buffer),
            Step::Read(blocks) => {
                asked.push(blocks);
                let at = blocks.first as usize * image.block;
                let len = blocks.count as usize * image.block;
                buffer = image.bytes[at..at + len].to_vec();
                step = reader.give(&buffer).unwrap();
            }
        }
    }
    panic!("the reader asked for more than eight runs: {asked:?}");
}

fn found(outcome: Outcome) -> Table {
    match outcome {
        Outcome::Found(table) => table,
        other => panic!("no table: {other:?}"),
    }
}

fn runs(list: &[(u64, u64)]) -> Vec<Blocks> {
    list.iter()
        .map(|&(first, count)| Blocks { first, count })
        .collect()
}

// --- Checksum ---

#[test]
fn the_checksum_matches_published_check_values() {
    // The check value of CRC-32 (ISO-HDLC) in Greg Cook's catalogue of
    // parametrised CRC algorithms, over the ASCII digits 1 to 9.
    assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    // Nothing: all ones in, all ones inverted out.
    assert_eq!(crc32(b""), 0);
    // Further published values, which Python's zlib.crc32 also gives.
    assert_eq!(crc32(b"a"), 0xE8B7_BE43);
    assert_eq!(crc32(b"abc"), 0x3524_41C2);
    assert_eq!(
        crc32(b"The quick brown fox jumps over the lazy dog"),
        0x414F_A339
    );
    assert_eq!(crc32(&[0; 32]), 0x190A_55AD);
    assert_eq!(crc32(&[0xFF; 32]), 0xFF6C_AB0B);
}

#[test]
fn the_checksum_can_be_taken_in_pieces() {
    let whole = crc32(b"123456789");
    assert_eq!(!crc_update(crc_update(!0, b"1234"), b"56789"), whole);
}

// --- GUIDs ---

#[test]
fn guids_are_stored_in_mixed_byte_order() {
    // UEFI 2.10, appendix A: the first three fields little-endian, the
    // last eight bytes as written. C12A7328-F81F-11D2-BA4B-00A0C93EC93B,
    // the EFI system partition's type (5.3.3, table 5.7).
    assert_eq!(
        types::EFI_SYSTEM.bytes(),
        [
            0x28, 0x73, 0x2A, 0xC1, 0x1F, 0xF8, 0xD2, 0x11, 0xBA, 0x4B, 0x00, 0xA0, 0xC9, 0x3E,
            0xC9, 0x3B
        ]
    );
    assert_eq!(
        types::EFI_SYSTEM.to_string(),
        "C12A7328-F81F-11D2-BA4B-00A0C93EC93B"
    );
    assert_eq!(
        types::LEGACY_MBR.to_string(),
        "024DEE41-33E7-11D3-9D69-0008C781F39F"
    );
    assert_eq!(
        format!("{:?}", types::LEGACY_MBR),
        "024DEE41-33E7-11D3-9D69-0008C781F39F"
    );
    let (a, b, c, d) = types::EFI_SYSTEM.fields();
    assert_eq!((a, b, c), (0xC12A_7328, 0xF81F, 0x11D2));
    assert_eq!(d, [0xBA, 0x4B, 0x00, 0xA0, 0xC9, 0x3E, 0xC9, 0x3B]);
}

#[test]
fn guids_print_every_digit() {
    let bytes = [
        0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0A, 0x0B, 0x0C, 0x0D, 0x0E,
        0x0F,
    ];
    let guid = Guid::from_bytes(bytes);
    assert_eq!(guid.to_string(), "03020100-0504-0706-0809-0A0B0C0D0E0F");
    assert_eq!(
        Guid::ZERO.to_string(),
        "00000000-0000-0000-0000-000000000000"
    );
    assert!(Guid::ZERO.is_zero() && types::UNUSED.is_zero());
    assert!(!guid.is_zero());
    assert_eq!(Guid::from_bytes([0xFF; 16]).to_string().len(), 36);
}

// --- The MBR ---

/// Block 0 with the marker and these four records, each written as table
/// 5.2 lays a record out: boot indicator at 0, starting CHS at 1, type at
/// 4, ending CHS at 5, StartingLBA at 8, SizeInLBA at 12.
fn mbr(records: [(u8, u32, u32); 4]) -> Vec<u8> {
    let mut b = vec![0u8; 512];
    for (i, (kind, start, size)) in records.iter().enumerate() {
        let at = 446 + 16 * i;
        b[at + 4] = *kind;
        put_u32(&mut b, at + 8, *start);
        put_u32(&mut b, at + 12, *size);
    }
    put(&mut b, 510, &[0x55, 0xAA]);
    b
}

#[test]
fn reads_a_protective_mbr() {
    // Table 5.4: boot indicator 0, starting CHS 0x000200 (bytes 00 02 00),
    // type 0xEE, ending CHS 0xFFFFFF, StartingLBA 1, SizeInLBA the disk
    // less one; the other three records zero; 0xAA55 at 510.
    let mut b = mbr([(0xEE, 1, 2047), (0, 0, 0), (0, 0, 0), (0, 0, 0)]);
    put(&mut b, 446 + 1, &[0x00, 0x02, 0x00]);
    put(&mut b, 446 + 5, &[0xFF, 0xFF, 0xFF]);
    let Ok(Mbr::Protective { record, index }) = read_mbr(&b) else {
        panic!("not protective: {:?}", read_mbr(&b));
    };
    assert_eq!(index, 0);
    assert_eq!(
        record,
        MbrRecord {
            boot_indicator: 0,
            starting_chs: [0x00, 0x02, 0x00],
            os_type: 0xEE,
            ending_chs: [0xFF, 0xFF, 0xFF],
            starting_lba: 1,
            size_in_lba: 2047,
        }
    );
    assert!(record.covers(&disk_512()));
    assert!(!record.covers(&Disk::new(BlockSize::B512, 4096).unwrap()));
    // A disk past 2^32 blocks: SizeInLBA 0xFFFFFFFF.
    let huge = Disk::new(BlockSize::B512, 1 << 40).unwrap();
    let full = MbrRecord {
        size_in_lba: u32::MAX,
        ..record
    };
    assert!(full.covers(&huge) && !record.covers(&huge));
    assert!(read_mbr(&b).unwrap().is_gpt());
}

#[test]
fn the_protective_record_may_be_any_of_the_four() {
    let b = mbr([(0, 0, 0), (0, 0, 0), (0xEE, 1, 99), (0, 0, 0)]);
    assert!(matches!(read_mbr(&b), Ok(Mbr::Protective { index: 2, .. })));
    // Only the first 512 bytes of a larger block are read.
    let mut big = b.clone();
    big.resize(4096, 0xA5);
    assert!(matches!(
        read_mbr(&big),
        Ok(Mbr::Protective { index: 2, .. })
    ));
}

#[test]
fn tells_a_hybrid_mbr_from_a_protective_one() {
    let b = mbr([(0xEE, 1, 63), (0x0C, 64, 1000), (0, 0, 0), (0, 0, 0)]);
    let Ok(Mbr::Hybrid { records, index }) = read_mbr(&b) else {
        panic!("not hybrid: {:?}", read_mbr(&b));
    };
    assert_eq!(index, 0);
    assert_eq!((records[1].os_type, records[1].starting_lba), (0x0C, 64));
    assert!(read_mbr(&b).unwrap().is_gpt());
    // A record with a type but no size is empty (5.2.1), so this is still
    // protective.
    let b = mbr([(0xEE, 1, 63), (0x0C, 64, 0), (0, 5, 5), (0, 0, 0)]);
    assert!(matches!(read_mbr(&b), Ok(Mbr::Protective { .. })));
}

#[test]
fn tells_a_legacy_mbr_from_a_protective_one() {
    let mut b = mbr([(0x83, 2048, 4096), (0x07, 6144, 100), (0, 0, 0), (0, 0, 0)]);
    put_u32(&mut b, 440, 0xDEAD_BEEF);
    b[446] = 0x80;
    let Ok(Mbr::Legacy { records, signature }) = read_mbr(&b) else {
        panic!("not legacy: {:?}", read_mbr(&b));
    };
    assert_eq!(signature, 0xDEAD_BEEF);
    assert_eq!(records[0].boot_indicator, 0x80);
    assert_eq!(
        (
            records[0].os_type,
            records[0].starting_lba,
            records[0].size_in_lba
        ),
        (0x83, 2048, 4096)
    );
    assert!(records[2].is_empty() && !records[1].is_empty());
    assert!(!read_mbr(&b).unwrap().is_gpt());
    // The marker alone: a legacy MBR with four empty records.
    let b = mbr([(0, 0, 0); 4]);
    assert!(matches!(read_mbr(&b), Ok(Mbr::Legacy { .. })));
}

#[test]
fn tells_a_blank_disk_from_one_without_a_marker() {
    assert_eq!(read_mbr(&[0; 512]), Ok(Mbr::Blank));
    assert_eq!(read_mbr(&[0; 4096]), Ok(Mbr::Blank));
    let mut b = mbr([(0xEE, 1, 2047), (0, 0, 0), (0, 0, 0), (0, 0, 0)]);
    b[511] = 0xAB;
    assert_eq!(read_mbr(&b), Ok(Mbr::Unrecognised));
    // The marker the wrong way round.
    put(&mut b, 510, &[0xAA, 0x55]);
    assert_eq!(read_mbr(&b), Ok(Mbr::Unrecognised));
    assert!(!Mbr::Blank.is_gpt() && !Mbr::Unrecognised.is_gpt());
}

#[test]
fn refuses_a_block_shorter_than_an_mbr() {
    assert_eq!(read_mbr(&[0; 511]), Err(Error::Length));
    assert_eq!(read_mbr(&[]), Err(Error::Length));
}

// --- The disk ---

#[test]
fn takes_only_the_block_sizes_it_knows() {
    assert_eq!(BlockSize::from_bytes(512), Ok(BlockSize::B512));
    assert_eq!(BlockSize::from_bytes(4096), Ok(BlockSize::B4096));
    for bytes in [0, 256, 1024, 2048, 8192, u64::MAX] {
        assert_eq!(BlockSize::from_bytes(bytes), Err(Error::BlockSize));
    }
    assert_eq!(BlockSize::B4096.bytes(), 4096);
    assert_eq!(Disk::new(BlockSize::B512, 2), Err(Error::DiskSize));
    assert_eq!(Disk::new(BlockSize::B512, 0), Err(Error::DiskSize));
    let disk = Disk::new(BlockSize::B4096, 3).unwrap();
    assert_eq!((disk.blocks(), disk.last()), (3, 2));
    assert_eq!(disk.block_size(), BlockSize::B4096);
    let run = Blocks { first: 2, count: 4 };
    assert_eq!(run.bytes(BlockSize::B4096), Some(16384));
    let run = Blocks {
        first: 0,
        count: u64::MAX,
    };
    assert_eq!(run.bytes(BlockSize::B512), None);
}

// --- The header ---

#[test]
fn reads_every_header_field() {
    let f = Fields {
        entries_crc: 0x1234_5678,
        ..fields_512()
    };
    let block = header_block(&f, 512);
    let h = Header::read(&block, &disk_512(), 1).unwrap();
    assert_eq!(h.revision(), 0x0001_0000);
    assert_eq!(h.header_size(), 92);
    assert_eq!(
        h.header_crc(),
        u32::from_le_bytes(block[16..20].try_into().unwrap())
    );
    assert_eq!(h.my_lba(), 1);
    assert_eq!(h.alternate_lba(), 2047);
    assert_eq!(h.usable(), (34, 2014));
    assert_eq!(
        h.disk_guid().to_string(),
        "01020304-0506-0708-090A-0B0C0D0E0F10"
    );
    assert_eq!(h.entry_count(), 128);
    assert_eq!(h.entry_size(), 128);
    assert_eq!(h.entries_crc(), 0x1234_5678);
    assert_eq!(h.entry_bytes(), 16384);
    // 16384 bytes in blocks of 512: 32 blocks, from block 2.
    assert_eq!(
        h.entry_blocks(),
        Blocks {
            first: 2,
            count: 32
        }
    );
}

#[test]
fn reads_a_backup_header() {
    // The backup: MyLBA the last block, AlternateLBA 1, the array just
    // before it, 2015 to 2046 (5.3.1).
    let f = Fields {
        my_lba: 2047,
        alternate_lba: 1,
        entries_lba: 2015,
        ..fields_512()
    };
    let h = Header::read(&header_block(&f, 512), &disk_512(), 2047).unwrap();
    assert_eq!((h.my_lba(), h.alternate_lba()), (2047, 1));
    assert_eq!(
        h.entry_blocks(),
        Blocks {
            first: 2015,
            count: 32
        }
    );
}

#[test]
fn reads_a_header_in_a_4096_byte_block() {
    // The same table on a 256-block disk of 4096-byte blocks: the array
    // takes 4 blocks, 2 to 5, usable 6 to 250, backup array 251 to 254.
    let disk = Disk::new(BlockSize::B4096, 256).unwrap();
    let f = Fields {
        alternate_lba: 255,
        first_usable: 6,
        last_usable: 250,
        ..fields_512()
    };
    let h = Header::read(&header_block(&f, 4096), &disk, 1).unwrap();
    assert_eq!(h.entry_blocks(), Blocks { first: 2, count: 4 });
    // A header may fill its block, and no more (table 5.5).
    let f = Fields {
        header_size: 4096,
        ..f
    };
    assert!(Header::read(&header_block(&f, 4096), &disk, 1).is_ok());
    let f = Fields {
        header_size: 4097,
        ..f
    };
    assert_eq!(
        Header::read(&header_block(&f, 4096), &disk, 1),
        Err(Error::HeaderSize)
    );
    // A 512-byte block handed to a 4096-byte disk.
    assert_eq!(
        Header::read(&header_block(&f, 512), &disk, 1),
        Err(Error::Length)
    );
}

#[test]
fn rounds_the_array_up_to_whole_blocks() {
    // 5 entries of 128 bytes are 640 bytes: two 512-byte blocks.
    let f = Fields {
        entry_count: 5,
        first_usable: 4,
        ..fields_512()
    };
    let h = read(&f).unwrap();
    assert_eq!((h.entry_bytes(), h.entry_blocks().count), (640, 2));
    // One entry of 128 bytes still takes a block.
    let f = Fields {
        entry_count: 1,
        ..f
    };
    assert_eq!(read(&f).unwrap().entry_blocks().count, 1);
    // 4 entries of 1024 bytes are 4096 bytes: 8 blocks.
    let f = Fields {
        entry_count: 4,
        entry_size: 1024,
        first_usable: 10,
        ..fields_512()
    };
    assert_eq!(read(&f).unwrap().entry_blocks().count, 8);
}

#[test]
fn refuses_a_wrong_marker() {
    let mut b = header_block(&fields_512(), 512);
    b[0] = b'e';
    seal(&mut b);
    assert_eq!(Header::read(&b, &disk_512(), 1), Err(Error::Signature));
    assert_eq!(
        Header::read(&[0; 512], &disk_512(), 1),
        Err(Error::Signature)
    );
}

#[test]
fn refuses_a_revision_other_than_1() {
    for revision in [0, 0x0000_FFFF, 0x0002_0000, 0xFFFF_0000] {
        let f = Fields {
            revision,
            ..fields_512()
        };
        assert_eq!(read(&f), Err(Error::Revision), "{revision:#x}");
    }
    // A later minor revision of 1 is taken.
    let f = Fields {
        revision: 0x0001_0001,
        ..fields_512()
    };
    assert_eq!(read(&f).map(|h| h.revision()), Ok(0x0001_0001));
}

#[test]
fn refuses_a_header_size_the_specification_does_not_allow() {
    // At least 92 and at most the block size (table 5.5).
    for size in [0, 91, 513, u32::MAX] {
        let f = Fields {
            header_size: size,
            ..fields_512()
        };
        assert_eq!(read(&f), Err(Error::HeaderSize), "{size}");
    }
    for size in [92, 200, 512] {
        let f = Fields {
            header_size: size,
            ..fields_512()
        };
        assert_eq!(read(&f).map(|h| h.header_size()), Ok(size));
    }
}

#[test]
fn checks_the_header_checksum_over_the_header_size() {
    let mut b = header_block(&fields_512(), 512);
    // A byte inside the 92: refused.
    b[60] ^= 1;
    assert_eq!(Header::read(&b, &disk_512(), 1), Err(Error::HeaderChecksum));
    b[60] ^= 1;
    // The checksum itself.
    b[16] ^= 0x80;
    assert_eq!(Header::read(&b, &disk_512(), 1), Err(Error::HeaderChecksum));
    b[16] ^= 0x80;
    // A byte past the 92: not covered, so still taken.
    b[92] = 0xFF;
    assert!(Header::read(&b, &disk_512(), 1).is_ok());
    // With a size of 200, that byte is covered.
    let f = Fields {
        header_size: 200,
        ..fields_512()
    };
    let mut b = header_block(&f, 512);
    b[150] = 1;
    assert_eq!(Header::read(&b, &disk_512(), 1), Err(Error::HeaderChecksum));
    seal(&mut b);
    assert!(Header::read(&b, &disk_512(), 1).is_ok());
}

#[test]
fn refuses_a_header_that_says_it_is_somewhere_else() {
    let b = header_block(&fields_512(), 512);
    assert_eq!(Header::read(&b, &disk_512(), 2047), Err(Error::Misplaced));
    assert_eq!(Header::read(&b, &disk_512(), 2), Err(Error::Misplaced));
    let f = Fields {
        my_lba: 2,
        ..fields_512()
    };
    assert_eq!(
        Header::read(&header_block(&f, 512), &disk_512(), 1),
        Err(Error::Misplaced)
    );
}

#[test]
fn refuses_an_other_copy_outside_the_disk_or_in_the_wrong_place() {
    // Outside the disk, block 0, or this block.
    for alternate in [2048, u64::MAX, 0, 1] {
        let f = Fields {
            alternate_lba: alternate,
            ..fields_512()
        };
        assert_eq!(read(&f), Err(Error::Alternate), "{alternate}");
    }
    // A backup header must point at block 1.
    let f = Fields {
        my_lba: 2047,
        alternate_lba: 2,
        entries_lba: 2015,
        ..fields_512()
    };
    assert_eq!(read(&f), Err(Error::Alternate));
}

#[test]
fn refuses_a_usable_range_that_is_wrong() {
    let cases = [
        // Ends before it starts.
        (100, 99),
        // Past the end of the disk.
        (34, 2048),
        (34, u64::MAX),
        // Takes in the backup header in 2047.
        (34, 2047),
        // Takes in the primary header, or block 0.
        (1, 2014),
        (0, 2014),
    ];
    for (first, last) in cases {
        let f = Fields {
            first_usable: first,
            last_usable: last,
            ..fields_512()
        };
        assert_eq!(read(&f), Err(Error::UsableRange), "{first} to {last}");
    }
    // One block is a range.
    let f = Fields {
        first_usable: 34,
        last_usable: 34,
        ..fields_512()
    };
    assert_eq!(read(&f).map(|h| h.usable()), Ok((34, 34)));
}

#[test]
fn refuses_an_entry_size_the_specification_does_not_allow() {
    // 128 times a power of two (table 5.5).
    for size in [0, 1, 64, 127, 129, 192, 384, 1000, u32::MAX] {
        let f = Fields {
            entry_size: size,
            entry_count: 1,
            ..fields_512()
        };
        assert_eq!(read(&f), Err(Error::EntrySize), "{size}");
    }
    for size in [128, 256, 512, 1024, 2048] {
        let f = Fields {
            entry_size: size,
            entry_count: 1,
            first_usable: 6,
            ..fields_512()
        };
        assert_eq!(read(&f).map(|h| h.entry_size()), Ok(size), "{size}");
    }
}

#[test]
fn refuses_an_entry_array_that_reaches_outside_its_place() {
    let cases = [
        // No entries at all.
        (2, 0),
        // 33 blocks from block 2 reach into the usable range at 34.
        (2, 129),
        // Starting in block 0 or on a header.
        (0, 128),
        (1, 128),
        (2047, 1),
        // Inside the usable range.
        (100, 1),
        // Past the end of the disk: 2047 is the last block and a header.
        (2048, 1),
        (u64::MAX, 1),
        // Reaching from the backup's place past the end of the disk.
        (2015, 4 * 33),
        // So many entries that they reach outside any disk this size:
        // 2^32 - 1 entries of 128 bytes are just under 512 GiB.
        (2, u32::MAX),
    ];
    for (lba, count) in cases {
        let f = Fields {
            entries_lba: lba,
            entry_count: count,
            ..fields_512()
        };
        assert_eq!(read(&f), Err(Error::EntryArray), "{lba}, {count}");
    }
    // The largest count and size do not overflow on the largest disk.
    let huge = Disk::new(BlockSize::B512, u64::MAX).unwrap();
    let f = Fields {
        alternate_lba: u64::MAX - 1,
        last_usable: u64::MAX - 2,
        first_usable: 1 << 60,
        entry_count: u32::MAX,
        entry_size: 1 << 31,
        ..fields_512()
    };
    let h = Header::read(&header_block(&f, 512), &huge, 1).unwrap();
    assert_eq!(h.entry_bytes(), u64::from(u32::MAX) << 31);
    assert_eq!(h.entry_blocks().count, u64::from(u32::MAX) << 22);
}

#[test]
fn the_array_may_sit_right_against_its_neighbours() {
    // From the block after the header to the block before the usable
    // range, and in the backup's place up to the block before its header.
    let f = Fields {
        entries_lba: 2,
        first_usable: 34,
        ..fields_512()
    };
    assert!(read(&f).is_ok());
    let f = Fields {
        my_lba: 2047,
        alternate_lba: 1,
        entries_lba: 2015,
        ..fields_512()
    };
    assert!(read(&f).is_ok());
    // One block later and it takes in the header.
    let f = Fields {
        entries_lba: 2016,
        last_usable: 2014,
        ..f
    };
    assert_eq!(read(&f), Err(Error::EntryArray));
}

// --- The partition entries ---

const LINUX: Guid = Guid::from_fields(
    0x0FC6_3DAF,
    0x8483,
    0x4772,
    [0x8E, 0x79, 0x3D, 0x69, 0xD8, 0x47, 0x7D, 0xE4],
);

#[test]
fn reads_every_entry_field() {
    let e = entry(
        types::EFI_SYSTEM,
        0xAB,
        34,
        289,
        0x8000_0000_0000_0005,
        "EFI system",
    );
    let a = array(128, 128, &[e]);
    let h = checked_header(fields_512(), &a);
    assert_eq!(check_entries(&h, &a), Ok(()));
    let all: Vec<Partition> = partitions(&h, &a).collect();
    assert_eq!(all.len(), 1);
    let p = all[0];
    assert_eq!(p.index, 0);
    assert_eq!(p.type_guid, types::EFI_SYSTEM);
    assert_eq!(p.unique_guid.bytes(), [0xAB; 16]);
    assert_eq!((p.first, p.last, p.blocks()), (34, 289, Some(256)));
    // Table 5.8: bit 0 required, bit 1 no block I/O, bit 2 legacy BIOS
    // bootable, bits 48 to 63 for the type.
    assert_eq!(p.attributes, Attributes(0x8000_0000_0000_0005));
    assert!(p.attributes.required());
    assert!(!p.attributes.no_block_io());
    assert!(p.attributes.legacy_bios_bootable());
    assert_eq!(p.attributes.type_specific(), 0x8000);
    assert!(Attributes(2).no_block_io() && !Attributes(2).required());
    assert_eq!(p.name.to_string(), "EFI system");
    assert_eq!(format!("{:?}", p.name), "\"EFI system\"");
    assert_eq!(p.name.units().len(), 10);
}

#[test]
fn reads_names_of_every_length() {
    // 36 code units fill the field with no zero after them.
    let long = "abcdefghijklmnopqrstuvwxyz0123456789";
    let e = entry(LINUX, 1, 100, 100, 0, long);
    let a = array(4, 128, &[e]);
    let h = checked_header(
        Fields {
            entry_count: 4,
            ..fields_512()
        },
        &a,
    );
    let p = partitions(&h, &a).next().unwrap();
    assert_eq!(p.name.to_string(), long);
    // Outside the basic plane: a surrogate pair, U+1F600.
    let e = entry(LINUX, 1, 100, 100, 0, "\u{1F600}x");
    let p = Partition::read(0, &e).unwrap();
    assert_eq!(p.name.units(), &[0xD83D, 0xDE00, 0x78]);
    assert_eq!(p.name.to_string(), "\u{1F600}x");
    // Half a pair on its own reads as U+FFFD.
    let mut e = entry(LINUX, 1, 100, 100, 0, "");
    put(&mut e, 56, &0xD800u16.to_le_bytes());
    put(&mut e, 58, &0x0041u16.to_le_bytes());
    assert_eq!(
        Partition::read(0, &e).unwrap().name.to_string(),
        "\u{FFFD}A"
    );
    // No name.
    let e = entry(LINUX, 1, 100, 100, 0, "");
    assert_eq!(Partition::read(0, &e).unwrap().name.to_string(), "");
}

#[test]
fn skips_unused_entries() {
    // A zero type marks an entry unused (table 5.7), whatever else it
    // holds.
    let used = entry(LINUX, 1, 100, 199, 0, "a");
    let junk = entry(Guid::ZERO, 9, 5, 1, u64::MAX, "junk");
    let later = entry(LINUX, 2, 300, 399, 0, "b");
    let a = array(128, 128, &[junk, used, junk, later]);
    let h = checked_header(fields_512(), &a);
    assert_eq!(check_entries(&h, &a), Ok(()));
    let indices: Vec<u32> = partitions(&h, &a).map(|p| p.index).collect();
    assert_eq!(indices, [1, 3]);
    // An array of nothing but unused entries.
    let a = array(128, 128, &[]);
    let h = checked_header(fields_512(), &a);
    assert_eq!(check_entries(&h, &a), Ok(()));
    assert_eq!(partitions(&h, &a).count(), 0);
}

#[test]
fn steps_through_entries_by_their_size() {
    // Entries of 256 bytes: the second starts at 256, and bytes 128 to 255
    // of each are reserved (table 5.6).
    let mut a = vec![0u8; 8 * 256];
    put(&mut a, 0, &entry(LINUX, 1, 100, 199, 0, "a"));
    put(&mut a, 256, &entry(LINUX, 2, 200, 299, 0, "b"));
    a[200] = 0xFF;
    let f = Fields {
        entry_count: 8,
        entry_size: 256,
        ..fields_512()
    };
    let h = checked_header(f, &a);
    assert_eq!(check_entries(&h, &a), Ok(()));
    let firsts: Vec<(u32, u64)> = partitions(&h, &a).map(|p| (p.index, p.first)).collect();
    assert_eq!(firsts, [(0, 100), (1, 200)]);
}

#[test]
fn checks_the_array_checksum_over_every_entry() {
    let a = array(128, 128, &[entry(LINUX, 1, 100, 199, 0, "a")]);
    let h = checked_header(fields_512(), &a);
    // A byte in an unused entry is still covered.
    let mut bad = a.clone();
    bad[16383] = 1;
    assert_eq!(check_entries(&h, &bad), Err(Error::EntryChecksum));
    // Bytes past the entries, in the rest of a block, are not.
    let f = Fields {
        entry_count: 5,
        first_usable: 4,
        ..fields_512()
    };
    let mut a = array(5, 128, &[entry(LINUX, 1, 100, 199, 0, "a")]);
    let h = checked_header(f, &a);
    a.resize(1024, 0xEE);
    assert_eq!(check_entries(&h, &a), Ok(()));
    assert_eq!(partitions(&h, &a).count(), 1);
}

#[test]
fn refuses_an_array_shorter_than_the_header_says() {
    let a = array(128, 128, &[]);
    let h = checked_header(fields_512(), &a);
    assert_eq!(check_entries(&h, &a[..16383]), Err(Error::Length));
    assert_eq!(check_entries(&h, &[]), Err(Error::Length));
    // Listing a short array stops at its end.
    let a = array(128, 128, &[entry(LINUX, 1, 100, 199, 0, "a")]);
    assert_eq!(partitions(&h, &a[..127]).count(), 0);
    assert_eq!(partitions(&h, &a[..128]).count(), 1);
}

fn check_pair(first: (u64, u64), second: (u64, u64)) -> Result<(), Error> {
    let a = array(
        128,
        128,
        &[
            entry(LINUX, 1, first.0, first.1, 0, "a"),
            entry(LINUX, 2, second.0, second.1, 0, "b"),
        ],
    );
    let h = checked_header(fields_512(), &a);
    check_entries(&h, &a)
}

#[test]
fn refuses_a_partition_that_ends_before_it_starts() {
    assert_eq!(check_pair((100, 199), (300, 299)), Err(Error::Reversed(1)));
    assert_eq!(check_pair((200, 100), (300, 400)), Err(Error::Reversed(0)));
    let e = entry(LINUX, 1, 300, 299, 0, "");
    assert_eq!(Partition::read(0, &e).unwrap().blocks(), None);
}

#[test]
fn refuses_a_partition_outside_the_usable_range() {
    // Usable is 34 to 2014.
    assert_eq!(check_pair((33, 100), (200, 300)), Err(Error::Outside(0)));
    assert_eq!(check_pair((100, 199), (2000, 2015)), Err(Error::Outside(1)));
    assert_eq!(
        check_pair((100, 199), (u64::MAX, u64::MAX)),
        Err(Error::Outside(1))
    );
    // From the first usable block to the last is fine.
    assert_eq!(check_pair((34, 34), (35, 2014)), Ok(()));
}

#[test]
fn refuses_partitions_that_overlap() {
    // Ends are inclusive, so sharing one block is an overlap.
    assert_eq!(
        check_pair((100, 200), (200, 300)),
        Err(Error::Overlap(0, 1))
    );
    assert_eq!(
        check_pair((200, 300), (100, 200)),
        Err(Error::Overlap(0, 1))
    );
    // One inside the other, either way round, and the same twice.
    assert_eq!(
        check_pair((100, 900), (200, 300)),
        Err(Error::Overlap(0, 1))
    );
    assert_eq!(
        check_pair((200, 300), (100, 900)),
        Err(Error::Overlap(0, 1))
    );
    assert_eq!(
        check_pair((100, 100), (100, 100)),
        Err(Error::Overlap(0, 1))
    );
    // Next to each other is fine.
    assert_eq!(check_pair((100, 199), (200, 300)), Ok(()));
    assert_eq!(check_pair((200, 300), (100, 199)), Ok(()));
    // The pair is named by index, with unused entries between.
    let a = array(
        128,
        128,
        &[
            entry(LINUX, 1, 100, 199, 0, ""),
            entry(Guid::ZERO, 0, 0, 0, 0, ""),
            entry(LINUX, 2, 300, 399, 0, ""),
            entry(LINUX, 3, 500, 599, 0, ""),
            entry(LINUX, 4, 350, 360, 0, ""),
        ],
    );
    let h = checked_header(fields_512(), &a);
    assert_eq!(check_entries(&h, &a), Err(Error::Overlap(2, 4)));
}

#[test]
fn checks_a_full_array_of_partitions() {
    // 128 partitions of 10 blocks side by side, the last one the most
    // the overlap check compares.
    let entries: Vec<[u8; 128]> = (0..128)
        .map(|i| entry(LINUX, i as u8, 34 + 10 * i, 43 + 10 * i, 0, ""))
        .collect();
    let a = array(128, 128, &entries);
    let h = checked_header(fields_512(), &a);
    assert_eq!(check_entries(&h, &a), Ok(()));
    assert_eq!(partitions(&h, &a).count(), 128);
    let mut entries = entries;
    entries[127] = entry(LINUX, 0, 43, 43, 0, "");
    let a = array(128, 128, &entries);
    let h = checked_header(fields_512(), &a);
    assert_eq!(check_entries(&h, &a), Err(Error::Overlap(0, 127)));
}

// --- Reading both copies ---

fn three() -> Vec<[u8; 128]> {
    vec![
        entry(types::EFI_SYSTEM, 1, 34, 289, 1, "boot"),
        entry(LINUX, 2, 290, 999, 0, "data"),
        entry(LINUX, 3, 1500, 2014, 0, "more"),
    ]
}

fn names(table: &Table, buffer: &[u8]) -> Vec<String> {
    table
        .partitions(buffer)
        .map(|p| p.name.to_string())
        .collect()
}

#[test]
fn reads_a_sound_disk_from_the_primary() {
    let image = Image::new(512, 2048, 128, &three());
    let (outcome, asked, buffer) = drive(&image, 16384);
    // Block 0, the primary header, the backup header, the backup's array,
    // the primary's array.
    assert_eq!(
        asked,
        runs(&[(0, 1), (1, 1), (2047, 1), (2015, 32), (2, 32)])
    );
    let table = found(outcome);
    assert_eq!(table.copy, TableCopy::Primary);
    assert_eq!((table.primary, table.backup), (Ok(()), Ok(())));
    assert_eq!((table.backup_lba, table.alternate), (2047, None));
    assert!(matches!(table.mbr, Mbr::Protective { index: 0, .. }));
    assert_eq!(table.header.my_lba(), 1);
    assert_eq!(names(&table, &buffer), ["boot", "data", "more"]);
}

#[test]
fn reads_a_sound_disk_with_4096_byte_blocks() {
    let entries = [entry(types::EFI_SYSTEM, 1, 6, 100, 0, "boot")];
    let image = Image::new(4096, 256, 128, &entries);
    let (outcome, asked, buffer) = drive(&image, 16384);
    assert_eq!(asked, runs(&[(0, 1), (1, 1), (255, 1), (251, 4), (2, 4)]));
    let table = found(outcome);
    assert_eq!(table.copy, TableCopy::Primary);
    assert_eq!(table.header.usable(), (6, 250));
    assert_eq!(names(&table, &buffer), ["boot"]);
}

#[test]
fn uses_the_backup_when_the_primary_header_is_damaged() {
    let mut image = Image::new(512, 2048, 128, &three());
    image.block_mut(1)[30] ^= 1;
    let (outcome, asked, buffer) = drive(&image, 16384);
    // With no primary to say where the backup is, the last block.
    assert_eq!(asked, runs(&[(0, 1), (1, 1), (2047, 1), (2015, 32)]));
    let table = found(outcome);
    assert_eq!(table.copy, TableCopy::Backup);
    assert_eq!(table.primary, Err(Error::HeaderChecksum));
    assert_eq!(table.backup, Ok(()));
    assert_eq!((table.backup_lba, table.alternate), (2047, None));
    assert_eq!(table.header.my_lba(), 2047);
    assert_eq!(names(&table, &buffer), ["boot", "data", "more"]);
    // A blank block 1 says why too.
    let mut image = Image::new(512, 2048, 128, &three());
    image.write_block(1, &[0; 512]);
    let table = found(drive(&image, 16384).0);
    assert_eq!(table.primary, Err(Error::Signature));
}

#[test]
fn uses_the_backup_when_the_primary_array_is_damaged() {
    let mut image = Image::new(512, 2048, 128, &three());
    let at = image.primary_array_at() + 40;
    image.bytes[at] ^= 1;
    let (outcome, asked, buffer) = drive(&image, 16384);
    // The backup's array is asked for again, so it is what the buffer
    // holds at the end.
    assert_eq!(
        asked,
        runs(&[(0, 1), (1, 1), (2047, 1), (2015, 32), (2, 32), (2015, 32)])
    );
    let table = found(outcome);
    assert_eq!(table.copy, TableCopy::Backup);
    assert_eq!(table.primary, Err(Error::EntryChecksum));
    assert_eq!((table.backup_lba, table.alternate), (2047, None));
    assert_eq!(names(&table, &buffer), ["boot", "data", "more"]);
}

#[test]
fn refuses_a_backup_array_that_changes_on_the_final_read() {
    let mut image = Image::new(512, 2048, 128, &three());
    let primary = image.primary_array_at();
    image.bytes[primary] ^= 1;

    let mut reader = Reader::new(image.disk(), 16384);
    for blocks in runs(&[(0, 1), (1, 1), (2047, 1), (2015, 32), (2, 32)]) {
        assert_eq!(reader.step(), Step::Read(blocks));
        let at = blocks.first as usize * image.block;
        let len = blocks.count as usize * image.block;
        reader.give(&image.bytes[at..at + len]).unwrap();
    }

    let backup = Blocks {
        first: 2015,
        count: 32,
    };
    assert_eq!(reader.step(), Step::Read(backup));
    let at = image.backup_array_at();
    let mut final_read = image.bytes[at..at + backup.count as usize * image.block].to_vec();
    final_read[0] ^= 1;
    assert!(matches!(
        reader.give(&final_read).unwrap(),
        Step::Done(Outcome::Damaged {
            primary: Error::EntryChecksum,
            backup: Error::EntryChecksum,
            ..
        })
    ));
}

#[test]
fn uses_the_primary_and_reports_a_damaged_backup() {
    // The backup header.
    let mut image = Image::new(512, 2048, 128, &three());
    image.block_mut(2047)[0] = 0;
    let (outcome, asked, buffer) = drive(&image, 16384);
    assert_eq!(asked, runs(&[(0, 1), (1, 1), (2047, 1), (2, 32)]));
    let table = found(outcome);
    assert_eq!(table.copy, TableCopy::Primary);
    assert_eq!(
        (table.primary, table.backup),
        (Ok(()), Err(Error::Signature))
    );
    // The primary names the last block, so there is nowhere else to look.
    assert_eq!((table.backup_lba, table.alternate), (2047, None));
    assert_eq!(names(&table, &buffer), ["boot", "data", "more"]);
    // The backup's array.
    let mut image = Image::new(512, 2048, 128, &three());
    let at = image.backup_array_at() + 5;
    image.bytes[at] ^= 0x10;
    let (outcome, asked, _) = drive(&image, 16384);
    assert_eq!(
        asked,
        runs(&[(0, 1), (1, 1), (2047, 1), (2015, 32), (2, 32)])
    );
    let table = found(outcome);
    assert_eq!(table.copy, TableCopy::Primary);
    assert_eq!(table.backup, Err(Error::EntryChecksum));
    assert_eq!((table.backup_lba, table.alternate), (2047, None));
}

#[test]
fn reports_both_copies_damaged() {
    let mut image = Image::new(512, 2048, 128, &three());
    image.block_mut(1)[0] = 0;
    image.block_mut(2047)[90] ^= 1;
    let (outcome, asked, _) = drive(&image, 16384);
    assert_eq!(asked, runs(&[(0, 1), (1, 1), (2047, 1)]));
    let Outcome::Damaged {
        mbr,
        primary,
        backup,
        backup_lba,
        alternate,
    } = outcome
    else {
        panic!("{outcome:?}");
    };
    assert!(mbr.is_gpt());
    assert_eq!((primary, backup), (Error::Signature, Error::HeaderChecksum));
    assert_eq!((backup_lba, alternate), (2047, None));
    // Both arrays.
    let mut image = Image::new(512, 2048, 128, &three());
    let (p, b) = (image.primary_array_at(), image.backup_array_at());
    image.bytes[p] ^= 1;
    image.bytes[b] ^= 1;
    let (outcome, asked, _) = drive(&image, 16384);
    assert_eq!(
        asked,
        runs(&[(0, 1), (1, 1), (2047, 1), (2015, 32), (2, 32)])
    );
    assert_eq!(
        outcome,
        Outcome::Damaged {
            mbr: read_mbr(&image.bytes[..512]).unwrap(),
            primary: Error::EntryChecksum,
            backup: Error::EntryChecksum,
            backup_lba: 2047,
            alternate: None,
        }
    );
    // The primary's array and the backup header.
    let mut image = Image::new(512, 2048, 128, &three());
    let p = image.primary_array_at();
    image.bytes[p] ^= 1;
    image.block_mut(2047)[0] = 0;
    let (outcome, asked, _) = drive(&image, 16384);
    assert_eq!(asked, runs(&[(0, 1), (1, 1), (2047, 1), (2, 32)]));
    assert!(matches!(
        outcome,
        Outcome::Damaged {
            primary: Error::EntryChecksum,
            backup: Error::Signature,
            backup_lba: 2047,
            alternate: None,
            ..
        }
    ));
    // The primary header and the backup's array.
    let mut image = Image::new(512, 2048, 128, &three());
    image.block_mut(1)[24] = 9;
    let b = image.backup_array_at();
    image.bytes[b + 100] ^= 1;
    let (outcome, _, _) = drive(&image, 16384);
    assert!(matches!(
        outcome,
        Outcome::Damaged {
            primary: Error::HeaderChecksum,
            backup: Error::EntryChecksum,
            ..
        }
    ));
}

#[test]
fn stops_at_a_disk_without_a_gpt() {
    let mut image = Image::new(512, 2048, 128, &three());
    image.write_block(0, &[0; 512]);
    let (outcome, asked, _) = drive(&image, 16384);
    assert_eq!(asked, runs(&[(0, 1)]));
    assert_eq!(outcome, Outcome::NotGpt(Mbr::Blank));
    let legacy = mbr([(0x83, 2048, 4096), (0, 0, 0), (0, 0, 0), (0, 0, 0)]);
    image.write_block(0, &legacy);
    assert!(matches!(
        drive(&image, 16384).0,
        Outcome::NotGpt(Mbr::Legacy { .. })
    ));
}

#[test]
fn reads_past_a_hybrid_mbr() {
    let mut image = Image::new(512, 2048, 128, &three());
    let hybrid = mbr([(0xEE, 1, 289), (0x0C, 290, 710), (0, 0, 0), (0, 0, 0)]);
    image.write_block(0, &hybrid);
    let table = found(drive(&image, 16384).0);
    assert!(matches!(table.mbr, Mbr::Hybrid { index: 0, .. }));
    assert_eq!(table.copy, TableCopy::Primary);
}

#[test]
fn reports_copies_that_differ() {
    let mut image = Image::new(512, 2048, 128, &three());
    // The backup with a different disk GUID, resealed: sound on its own.
    image.block_mut(2047)[60] ^= 1;
    seal(image.block_mut(2047));
    let table = found(drive(&image, 16384).0);
    assert_eq!(table.copy, TableCopy::Primary);
    assert_eq!(table.backup, Err(Error::CopiesDiffer));
    // The backup's array with a different partition, resealed in its
    // header.
    let mut image = Image::new(512, 2048, 128, &three());
    let b = image.backup_array_at();
    put_u64(&mut image.bytes, b + 128 + 40, 998);
    let crc = crc32(&image.bytes[b..b + 16384]);
    put_u32(image.block_mut(2047), 88, crc);
    seal(image.block_mut(2047));
    let table = found(drive(&image, 16384).0);
    assert_eq!(table.backup, Err(Error::CopiesDiffer));
}

#[test]
fn reads_the_backup_where_the_primary_says() {
    // A disk grown after the table was made: the backup is not at the
    // end, and the primary says where it is.
    let small = Image::new(512, 2048, 128, &three());
    let mut grown = small.bytes.clone();
    grown.resize(4096 * 512, 0);
    let image = Image {
        bytes: grown,
        block: 512,
        blocks: 4096,
        array_blocks: 32,
    };
    let (outcome, asked, _) = drive(&image, 16384);
    assert_eq!(
        asked,
        runs(&[(0, 1), (1, 1), (2047, 1), (2015, 32), (2, 32)])
    );
    let table = found(outcome);
    assert_eq!((table.primary, table.backup), (Ok(()), Ok(())));
    assert_eq!((table.backup_lba, table.alternate), (2047, None));
    assert_eq!(image.last(), 4095);
    // With the primary's array damaged the backup where the primary says
    // is used; the last block is not read.
    let mut image = grown_with_a_copy_at_the_end();
    image.bytes[2 * 512 + 40] ^= 1;
    let (outcome, asked, buffer) = drive(&image, 16384);
    assert_eq!(
        asked,
        runs(&[(0, 1), (1, 1), (2047, 1), (2015, 32), (2, 32), (2015, 32)])
    );
    let table = found(outcome);
    assert_eq!(table.copy, TableCopy::Backup);
    assert_eq!(table.primary, Err(Error::EntryChecksum));
    assert_eq!(table.header.my_lba(), 2047);
    assert_eq!((table.backup_lba, table.alternate), (2047, None));
    assert_eq!(names(&table, &buffer), ["boot", "data", "more"]);
}

/// The 2048-block disk of [`three`] grown to 4096 blocks, its primary
/// still naming the backup in 2047, with a second sound backup written
/// where the specification puts one: header in the last block, 4095, and
/// array in 4063 to 4094.
fn grown_with_a_copy_at_the_end() -> Image {
    let small = Image::new(512, 2048, 128, &three());
    let mut bytes = small.bytes.clone();
    bytes.resize(4096 * 512, 0);
    let mut image = Image {
        bytes,
        block: 512,
        blocks: 4096,
        array_blocks: 32,
    };
    let a = small.bytes[small.primary_array_at()..][..16384].to_vec();
    put(&mut image.bytes, 4063 * 512, &a);
    let end = Fields {
        my_lba: 4095,
        alternate_lba: 1,
        entries_lba: 4063,
        entries_crc: crc32(&a),
        ..fields_512()
    };
    image.write_block(4095, &header_block(&end, 512));
    image
}

/// The primary's first partition is reversed, and the backup array at
/// 2015 changes between its successful check and its required reread.
fn changed_backup_reread(image: &mut Image) -> Reader {
    put_u64(&mut image.bytes, 2 * 512 + 40, 0);
    let crc = crc32(&image.bytes[2 * 512..34 * 512]);
    put_u32(image.block_mut(1), 88, crc);
    seal(image.block_mut(1));

    let mut reader = Reader::new(image.disk(), 16384);
    for blocks in runs(&[(0, 1), (1, 1), (2047, 1), (2015, 32), (2, 32)]) {
        assert_eq!(reader.step(), Step::Read(blocks));
        let start = blocks.first as usize * 512;
        let len = blocks.count as usize * 512;
        reader.give(&image.bytes[start..start + len]).unwrap();
    }
    assert_eq!(
        reader.step(),
        Step::Read(Blocks {
            first: 2015,
            count: 32
        })
    );
    image.bytes[2015 * 512 + 40] ^= 1;
    reader.give(&image.bytes[2015 * 512..2047 * 512]).unwrap();
    reader
}

#[test]
fn tries_the_last_block_when_an_interior_backup_changes_on_reread() {
    let mut image = grown_with_a_copy_at_the_end();
    let mut reader = changed_backup_reread(&mut image);
    assert_eq!(
        reader.step(),
        Step::Read(Blocks {
            first: 4095,
            count: 1
        })
    );

    // The same first six reads, followed by a missing final header.
    let mbr = read_mbr(&image.bytes[..512]).unwrap();
    let alternate = Some((2047, Error::EntryChecksum));
    let mut missing = reader;
    assert_eq!(
        missing.give(&[0; 512]).unwrap(),
        Step::Done(Outcome::Damaged {
            mbr,
            primary: Error::Reversed(0),
            backup: Error::Signature,
            backup_lba: 4095,
            alternate,
        })
    );

    assert_eq!(
        reader.give(&image.bytes[4095 * 512..]).unwrap(),
        Step::Read(Blocks {
            first: 4063,
            count: 32
        })
    );
    let buffer = &image.bytes[4063 * 512..4095 * 512];
    let Step::Done(Outcome::Found(table)) = reader.give(buffer).unwrap() else {
        panic!("the valid final backup was not used");
    };
    assert_eq!(table.copy, TableCopy::Backup);
    assert_eq!(table.header.my_lba(), 4095);
    assert_eq!(table.backup_lba, 4095);
    assert_eq!(table.primary, Err(Error::Reversed(0)));
    assert_eq!(table.backup, Ok(()));
    assert_eq!(table.alternate, alternate);
    assert_eq!(names(&table, buffer), ["boot", "data", "more"]);
}

#[test]
fn stops_when_the_changed_backup_is_already_at_the_last_block() {
    let mut image = Image::new(512, 2048, 128, &three());
    let mbr = read_mbr(&image.bytes[..512]).unwrap();
    assert_eq!(
        changed_backup_reread(&mut image).step(),
        Step::Done(Outcome::Damaged {
            mbr,
            primary: Error::Reversed(0),
            backup: Error::EntryChecksum,
            backup_lba: 2047,
            alternate: None,
        })
    );
}

/// The copy where the primary says (2047) can be damaged in its header or
/// its array; for each, what is read and reported when the copy in the
/// last block (4095) is sound or not, and the primary's array is sound or
/// not.
#[test]
fn looks_in_the_last_block_when_the_copy_where_the_primary_says_fails() {
    let alt_header = |image: &mut Image| image.block_mut(2047)[0] = 0;
    let alt_array = |image: &mut Image| image.bytes[2015 * 512 + 40] ^= 1;
    let (header_error, array_error) = (Error::Signature, Error::EntryChecksum);
    for (damage, error, alt_runs) in [
        (alt_header as fn(&mut Image), header_error, &[(2047, 1)][..]),
        (
            alt_array as fn(&mut Image),
            array_error,
            &[(2047, 1), (2015, 32)][..],
        ),
    ] {
        let start = [(0, 1), (1, 1)];
        let with = |rest: &[(u64, u64)]| {
            let mut all = start.to_vec();
            all.extend_from_slice(alt_runs);
            all.extend_from_slice(rest);
            runs(&all)
        };
        // The last block sound, the primary's array sound: the primary is
        // used, and the backup in 4095 is sound but is not where the
        // primary says, so the copies differ.
        let mut image = grown_with_a_copy_at_the_end();
        damage(&mut image);
        let (outcome, asked, buffer) = drive(&image, 16384);
        assert_eq!(asked, with(&[(4095, 1), (4063, 32), (2, 32)]));
        let table = found(outcome);
        assert_eq!(table.copy, TableCopy::Primary);
        assert_eq!(table.backup, Err(Error::CopiesDiffer));
        assert_eq!(table.backup_lba, 4095);
        assert_eq!(table.alternate, Some((2047, error)));
        assert_eq!(names(&table, &buffer), ["boot", "data", "more"]);
        // The last block sound, the primary's array damaged: the backup in
        // 4095 is used, its array asked for again.
        let mut image = grown_with_a_copy_at_the_end();
        damage(&mut image);
        image.bytes[2 * 512 + 40] ^= 1;
        let (outcome, asked, buffer) = drive(&image, 16384);
        assert_eq!(asked, with(&[(4095, 1), (4063, 32), (2, 32), (4063, 32)]));
        let table = found(outcome);
        assert_eq!(table.copy, TableCopy::Backup);
        assert_eq!(table.primary, Err(Error::EntryChecksum));
        assert_eq!(table.backup, Ok(()));
        assert_eq!(table.header.my_lba(), 4095);
        assert_eq!(table.backup_lba, 4095);
        assert_eq!(table.alternate, Some((2047, error)));
        assert_eq!(names(&table, &buffer), ["boot", "data", "more"]);
        // The last block's header damaged, the primary's array sound.
        let mut image = grown_with_a_copy_at_the_end();
        damage(&mut image);
        image.block_mut(4095)[70] ^= 1;
        let (outcome, asked, buffer) = drive(&image, 16384);
        assert_eq!(asked, with(&[(4095, 1), (2, 32)]));
        let table = found(outcome);
        assert_eq!(table.copy, TableCopy::Primary);
        assert_eq!(table.backup, Err(Error::HeaderChecksum));
        assert_eq!(table.backup_lba, 4095);
        assert_eq!(table.alternate, Some((2047, error)));
        assert_eq!(names(&table, &buffer), ["boot", "data", "more"]);
        // The last block's array damaged, the primary's array damaged.
        let mut image = grown_with_a_copy_at_the_end();
        damage(&mut image);
        image.bytes[4063 * 512 + 40] ^= 1;
        image.bytes[2 * 512 + 40] ^= 1;
        let (outcome, asked, _) = drive(&image, 16384);
        assert_eq!(asked, with(&[(4095, 1), (4063, 32), (2, 32)]));
        assert_eq!(
            outcome,
            Outcome::Damaged {
                mbr: read_mbr(&image.bytes[..512]).unwrap(),
                primary: Error::EntryChecksum,
                backup: Error::EntryChecksum,
                backup_lba: 4095,
                alternate: Some((2047, error)),
            }
        );
        // Nothing in the last block, as on a grown disk, and the primary's
        // array damaged.
        let mut image = grown_with_a_copy_at_the_end();
        damage(&mut image);
        image.write_block(4095, &[0; 512]);
        image.bytes[2 * 512 + 40] ^= 1;
        let (outcome, asked, _) = drive(&image, 16384);
        assert_eq!(asked, with(&[(4095, 1), (2, 32)]));
        assert!(matches!(
            outcome,
            Outcome::Damaged {
                primary: Error::EntryChecksum,
                backup: Error::Signature,
                backup_lba: 4095,
                alternate: Some((2047, e)),
                ..
            } if e == error
        ));
    }
}

/// A 300-block disk of 512-byte blocks in the usual layout (usable 34 to
/// 266, the backup's array in 267 to 298 and its header in 299) whose
/// primary header names block 270, inside the backup's array, as its other
/// copy, resealed so that the header passes its checks.
fn primary_naming_270() -> Image {
    let entries = [
        entry(types::EFI_SYSTEM, 1, 34, 100, 1, "boot"),
        entry(LINUX, 2, 101, 266, 0, "data"),
    ];
    let mut image = Image::new(512, 300, 128, &entries);
    put_u64(image.block_mut(1), 32, 270);
    seal(image.block_mut(1));
    image
}

#[test]
fn looks_in_the_last_block_when_the_copy_the_primary_names_is_unusable() {
    // UEFI 2.10, 5.3.1: the backup header "must be located in the last
    // LBA of the device". With the primary's array damaged and nothing
    // usable in block 270, the backup in block 299 is read and used.
    let mut image = primary_naming_270();
    let at = image.primary_array_at() + 40;
    image.bytes[at] ^= 1;
    let (outcome, asked, buffer) = drive(&image, 16384);
    assert_eq!(
        asked,
        runs(&[
            (0, 1),
            (1, 1),
            (270, 1),
            (299, 1),
            (267, 32),
            (2, 32),
            (267, 32)
        ])
    );
    let table = found(outcome);
    assert_eq!(table.copy, TableCopy::Backup);
    assert_eq!(table.primary, Err(Error::EntryChecksum));
    assert_eq!(table.backup, Ok(()));
    assert_eq!(table.header.my_lba(), 299);
    // What is reported says which block each result describes.
    assert_eq!(table.backup_lba, 299);
    assert_eq!(table.alternate, Some((270, Error::Signature)));
    assert_eq!(names(&table, &buffer), ["boot", "data"]);
    // With the primary's array sound the primary is used, and the copy in
    // 299 is reported as differing: the primary names 270, not 299.
    let image = primary_naming_270();
    let (outcome, asked, buffer) = drive(&image, 16384);
    assert_eq!(
        asked,
        runs(&[(0, 1), (1, 1), (270, 1), (299, 1), (267, 32), (2, 32)])
    );
    let table = found(outcome);
    assert_eq!(table.copy, TableCopy::Primary);
    assert_eq!(table.backup, Err(Error::CopiesDiffer));
    assert_eq!(table.backup_lba, 299);
    assert_eq!(table.alternate, Some((270, Error::Signature)));
    assert_eq!(names(&table, &buffer), ["boot", "data"]);
}

#[test]
fn refuses_an_array_larger_than_the_limit() {
    let image = Image::new(512, 2048, 128, &three());
    let (outcome, asked, _) = drive(&image, 16383);
    assert_eq!(asked, runs(&[(0, 1), (1, 1), (2047, 1)]));
    assert!(matches!(
        outcome,
        Outcome::Damaged {
            primary: Error::ArrayTooLarge,
            backup: Error::ArrayTooLarge,
            ..
        }
    ));
    // The limit counts whole blocks: 5 entries take 640 bytes but two
    // blocks, 1024.
    let image = Image::new(512, 2048, 5, &three());
    assert!(matches!(drive(&image, 1023).0, Outcome::Damaged { .. }));
    assert!(matches!(drive(&image, 1024).0, Outcome::Found(_)));
}

#[test]
fn refuses_bytes_of_the_wrong_length_and_bytes_after_the_end() {
    let image = Image::new(512, 2048, 128, &three());
    let mut reader = Reader::new(image.disk(), 16384);
    assert_eq!(reader.give(&image.bytes[..511]), Err(Error::Length));
    assert_eq!(reader.give(&image.bytes[..513]), Err(Error::Length));
    assert_eq!(reader.give(&[]), Err(Error::Length));
    // Still where it was.
    assert_eq!(reader.step(), Step::Read(Blocks { first: 0, count: 1 }));
    let step = reader.give(&image.bytes[..512]).unwrap();
    assert_eq!(step, Step::Read(Blocks { first: 1, count: 1 }));
    let mut blank = Reader::new(image.disk(), 16384);
    let done = blank.give(&[0; 512]).unwrap();
    assert_eq!(done, Step::Done(Outcome::NotGpt(Mbr::Blank)));
    assert_eq!(blank.give(&[0; 512]), Err(Error::Finished));
    assert_eq!(blank.step(), done);
}

// --- Real tables ---

/// Rebuilds a disk image from records of its non-zero bytes: a 64-bit
/// byte offset, a 32-bit length and that many bytes, little-endian.
fn rebuild(records: &[u8], size: usize) -> Vec<u8> {
    let mut image = vec![0u8; size];
    let mut rest = records;
    while !rest.is_empty() {
        let at = u64::from_le_bytes(rest[..8].try_into().unwrap()) as usize;
        let len = u32::from_le_bytes(rest[8..12].try_into().unwrap()) as usize;
        image[at..at + len].copy_from_slice(&rest[12..12 + len]);
        rest = &rest[12 + len..];
    }
    image
}

#[test]
fn reads_a_table_sfdisk_made_on_512_byte_blocks() {
    let bytes = rebuild(include_bytes!("../tests/data/sfdisk-512.bin"), 1 << 20);
    let image = Image {
        bytes,
        block: 512,
        blocks: 2048,
        array_blocks: 32,
    };
    let (outcome, asked, buffer) = drive(&image, 16384);
    assert_eq!(
        asked,
        runs(&[(0, 1), (1, 1), (2047, 1), (2015, 32), (2, 32)])
    );
    let table = found(outcome);
    let Mbr::Protective { record, index: 0 } = table.mbr else {
        panic!("{:?}", table.mbr);
    };
    assert!(record.covers(&image.disk()));
    assert_eq!(record.starting_chs, [0x00, 0x02, 0x00]);
    assert_eq!(
        (table.copy, table.primary, table.backup),
        (TableCopy::Primary, Ok(()), Ok(()))
    );
    let h = table.header;
    // What `sfdisk --dump` printed, and the checksums in the file.
    assert_eq!(
        h.disk_guid().to_string(),
        "5B1D3E7A-9C2F-4E61-8A0B-1C2D3E4F5061"
    );
    assert_eq!(h.usable(), (34, 2014));
    assert_eq!((h.my_lba(), h.alternate_lba()), (1, 2047));
    assert_eq!(
        (h.entry_count(), h.entry_size(), h.header_size()),
        (128, 128, 92)
    );
    assert_eq!(
        (h.header_crc(), h.entries_crc()),
        (0x8E95_98B5, 0x2F18_7545)
    );
    let all: Vec<Partition> = table.partitions(&buffer).collect();
    assert_eq!(all.len(), 3);
    let expect = [
        (
            0,
            "C12A7328-F81F-11D2-BA4B-00A0C93EC93B",
            "0A1B2C3D-4E5F-4071-8293-A4B5C6D7E8F9",
            34,
            289,
            1,
            "EFI system",
        ),
        (
            1,
            "0FC63DAF-8483-4772-8E79-3D69D8477DE4",
            "F0E1D2C3-B4A5-4697-8879-6A5B4C3D2E1F",
            290,
            1313,
            1 << 60 | 1 << 2,
            "Bismuth data",
        ),
        (
            2,
            "EBD0A0A2-B9E5-4433-87C0-68B6B72699C7",
            "11223344-5566-4778-899A-ABBCCDDEEFF0",
            1400,
            1999,
            0,
            "\u{DC}n\u{EF}code \u{2713}",
        ),
    ];
    for (p, e) in all.iter().zip(expect) {
        assert_eq!(p.index, e.0);
        assert_eq!(p.type_guid.to_string(), e.1);
        assert_eq!(p.unique_guid.to_string(), e.2);
        assert_eq!((p.first, p.last), (e.3, e.4));
        assert_eq!(p.attributes.0, e.5);
        assert_eq!(p.name.to_string(), e.6);
    }
    assert_eq!(all[0].type_guid, types::EFI_SYSTEM);
    assert!(all[0].attributes.required());
    assert!(all[1].attributes.legacy_bios_bootable());
    assert_eq!(all[1].attributes.type_specific(), 1 << 12);
    // The backup is read and checked the same way.
    let mut damaged = image.bytes.clone();
    damaged[512..1024].fill(0);
    let image = Image {
        bytes: damaged,
        ..image
    };
    let (outcome, _, buffer) = drive(&image, 16384);
    let table = found(outcome);
    assert_eq!(
        (table.copy, table.primary),
        (TableCopy::Backup, Err(Error::Signature))
    );
    assert_eq!(table.header.header_crc(), 0x3DE7_B6BE);
    assert_eq!(table.header.entry_blocks().first, 2015);
    assert_eq!(table.partitions(&buffer).collect::<Vec<_>>(), all);
}

#[test]
fn reads_a_table_sfdisk_made_on_4096_byte_blocks() {
    let bytes = rebuild(include_bytes!("../tests/data/sfdisk-4096.bin"), 1 << 20);
    let image = Image {
        bytes,
        block: 4096,
        blocks: 256,
        array_blocks: 4,
    };
    let (outcome, asked, buffer) = drive(&image, 16384);
    assert_eq!(asked, runs(&[(0, 1), (1, 1), (255, 1), (251, 4), (2, 4)]));
    let table = found(outcome);
    let Mbr::Protective { record, .. } = table.mbr else {
        panic!("{:?}", table.mbr);
    };
    assert_eq!((record.starting_lba, record.size_in_lba), (1, 255));
    assert_eq!(
        (table.copy, table.primary, table.backup),
        (TableCopy::Primary, Ok(()), Ok(()))
    );
    let h = table.header;
    assert_eq!(
        h.disk_guid().to_string(),
        "6C2E4F8B-AD30-4F72-9B1C-2D3E4F506172"
    );
    assert_eq!(h.usable(), (6, 250));
    assert_eq!(
        (h.header_crc(), h.entries_crc()),
        (0x8648_CC5F, 0x9C08_22C8)
    );
    let all: Vec<Partition> = table.partitions(&buffer).collect();
    assert_eq!(all.len(), 2);
    assert_eq!(all[0].type_guid, types::EFI_SYSTEM);
    assert_eq!(
        all[0].unique_guid.to_string(),
        "1B2C3D4E-5F60-4182-93A4-B5C6D7E8F90A"
    );
    assert_eq!((all[0].first, all[0].last, all[0].attributes.0), (6, 69, 0));
    assert_eq!(all[0].name.to_string(), "EFI system");
    assert_eq!(
        all[1].type_guid.to_string(),
        "0FC63DAF-8483-4772-8E79-3D69D8477DE4"
    );
    assert_eq!(
        all[1].unique_guid.to_string(),
        "E1D2C3B4-A596-4788-796A-5B4C3D2E1F00"
    );
    assert_eq!((all[1].first, all[1].last), (70, 219));
    assert_eq!(all[1].attributes.type_specific(), 0x8001);
    assert_eq!(all[1].name.to_string(), "Bismuth data");
    // Its backup header.
    let backup = Header::read(&image.bytes[255 * 4096..], &image.disk(), 255).unwrap();
    assert_eq!(backup.header_crc(), 0xFAA7_7CD1);
    assert_eq!(
        backup.entry_blocks(),
        Blocks {
            first: 251,
            count: 4
        }
    );
}

// --- Random input ---

/// A tiny xorshift generator (Marsaglia, 2003) so the randomised tests are
/// the same on every run without a dependency.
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

    fn fill(&mut self, bytes: &mut [u8]) {
        for byte in bytes {
            *byte = self.next() as u8;
        }
    }

    /// A number near one of the values that matter, or any.
    fn near(&mut self, values: &[u64]) -> u64 {
        let base = values[self.below(values.len() as u64) as usize];
        match self.below(8) {
            0 => self.next(),
            1 | 2 => base.wrapping_add(self.below(5)).wrapping_sub(2),
            _ => base,
        }
    }
}

/// What every sound table must satisfy, worked out again from the bytes:
/// the partitions lie in the usable range, end after they start and
/// share no block.
fn assert_sound(header: &Header, buffer: &[u8], disk: &Disk) {
    let (first, last) = header.usable();
    assert!(first <= last && last < disk.blocks());
    let array = header.entry_blocks();
    assert!(array.count > 0 && array.first + array.count <= disk.blocks());
    assert!(array.first + array.count <= first || array.first > last);
    let all: Vec<Partition> = partitions(header, buffer).collect();
    for (i, p) in all.iter().enumerate() {
        assert!(first <= p.first && p.first <= p.last && p.last <= last);
        for q in &all[..i] {
            assert!(p.last < q.first || q.last < p.first);
        }
    }
}

#[test]
fn random_bytes_never_panic() {
    let mut random = Random(0x9E37_79B9_7F4A_7C15);
    let disks = [
        Disk::new(BlockSize::B512, 2048).unwrap(),
        Disk::new(BlockSize::B4096, 256).unwrap(),
        Disk::new(BlockSize::B512, 3).unwrap(),
        Disk::new(BlockSize::B512, u64::MAX).unwrap(),
    ];
    let mut block = vec![0u8; 4096 + 16];
    for _ in 0..20_000 {
        let len = random.below(block.len() as u64) as usize;
        random.fill(&mut block[..len]);
        let bytes = &block[..len];
        let _ = read_mbr(bytes);
        let disk = disks[random.below(4) as usize];
        let at = random.near(&[1, disk.last(), 0]);
        if let Ok(h) = Header::read(bytes, &disk, at) {
            assert_sound(&h, &[], &disk);
        }
        let reader = Reader::new(disk, 16384);
        let mut reader = reader;
        let _ = reader.give(bytes);
    }
}

#[test]
fn random_headers_with_good_checksums_are_checked_in_full() {
    // Random bytes rarely pass the checksum, so these are headers built
    // with random fields near the values that matter and then sealed: they
    // reach every position check.
    let mut random = Random(0x0123_4567_89AB_CDEF);
    let mut accepted = 0;
    for _ in 0..50_000 {
        let (disk, block) = if random.below(2) == 0 {
            (Disk::new(BlockSize::B512, 2048).unwrap(), 512)
        } else {
            (Disk::new(BlockSize::B4096, 256).unwrap(), 4096)
        };
        // The usual layout of this disk's primary or backup header, each
        // field then left alone, moved a little or replaced.
        let n = disk.blocks();
        let array = (16384 / block) as u64;
        let primary = random.below(2) == 0;
        let at = if primary { 1 } else { n - 1 };
        let f = Fields {
            revision: random.near(&[0x0001_0000]) as u32,
            header_size: random.near(&[92, block as u64]) as u32,
            my_lba: random.near(&[at]),
            alternate_lba: random.near(&[if primary { n - 1 } else { 1 }]),
            first_usable: random.near(&[2 + array]),
            last_usable: random.near(&[n - 2 - array]),
            entries_lba: random.near(&[if primary { 2 } else { n - 1 - array }]),
            entry_count: random.near(&[128, 1, u64::from(u32::MAX)]) as u32,
            entry_size: random.near(&[128, 256]) as u32,
            entries_crc: random.next() as u32,
        };
        let mut b = header_block(&f, block);
        if random.below(8) == 0 {
            let i = random.below(block as u64) as usize;
            b[i] ^= 1 << random.below(8);
        }
        if let Ok(h) = Header::read(&b, &disk, at) {
            accepted += 1;
            assert_eq!(h.my_lba(), at);
            assert!(h.alternate_lba() < n && h.alternate_lba() != at && h.alternate_lba() != 0);
            let size = h.entry_size();
            assert!(size >= 128 && size.is_power_of_two());
            assert_sound(&h, &[], &disk);
            let array = h.entry_blocks();
            assert!(!(array.first..array.first + array.count).contains(&h.alternate_lba()));
            assert!(!(array.first..array.first + array.count).contains(&at));
        }
    }
    // Enough of them pass to mean the checks after the checksum ran.
    assert!(accepted > 1000, "{accepted}");
}

#[test]
fn random_arrays_are_checked_or_refused() {
    let mut random = Random(0xDEAD_BEEF_CAFE_F00D);
    let mut sound = 0;
    for _ in 0..3000 {
        // Entries with random ranges near each other and the usable edges.
        let count = 1 + random.below(16) as usize;
        let entries: Vec<[u8; 128]> = (0..count)
            .map(|i| {
                let kind = if random.below(4) == 0 {
                    Guid::ZERO
                } else {
                    LINUX
                };
                let first = random.near(&[34, 100, 200, 2014, 0]);
                let last = random.near(&[first, first.wrapping_add(50), 2014, 2015]);
                entry(kind, i as u8, first, last, random.next(), "x")
            })
            .collect();
        let mut a = array(128, 128, &entries);
        let h = checked_header(fields_512(), &a);
        if random.below(4) == 0 {
            let i = random.below(a.len() as u64) as usize;
            a[i] ^= 1 + random.below(255) as u8;
            assert_eq!(check_entries(&h, &a), Err(Error::EntryChecksum));
            continue;
        }
        match check_entries(&h, &a) {
            Ok(()) => {
                sound += 1;
                assert_sound(&h, &a, &disk_512());
            }
            Err(Error::Reversed(i) | Error::Outside(i)) => {
                let p = Partition::read(i, &a[i as usize * 128..]).unwrap();
                assert!(p.first > p.last || p.first < 34 || p.last > 2014);
            }
            Err(Error::Overlap(i, j)) => {
                assert!(i < j);
                let p = Partition::read(i, &a[i as usize * 128..]).unwrap();
                let q = Partition::read(j, &a[j as usize * 128..]).unwrap();
                assert!(p.first <= q.last && q.first <= p.last);
            }
            Err(other) => panic!("{other:?}"),
        }
        // Random bytes as an array.
        random.fill(&mut a);
        let _ = check_entries(&h, &a);
        assert!(partitions(&h, &a).count() <= 128);
    }
    assert!(sound > 100, "{sound}");
}

#[test]
fn randomly_damaged_tables_fall_back_as_they_should() {
    let mut random = Random(0x5555_AAAA_1234_9876);
    for round in 0..1500 {
        let (block, blocks) = if round % 2 == 0 {
            (512, 2048)
        } else {
            (4096, 256)
        };
        let entries = [
            entry(types::EFI_SYSTEM, 1, 6 + 34, 6 + 40, 1, "one"),
            entry(LINUX, 2, 6 + 41, 6 + 100, 0, "two"),
        ];
        let clean = Image::new(block, blocks, 128, &entries);
        let mut image = Image::new(block, blocks, 128, &entries);
        // The bytes the checksums and the MBR check cover: the four MBR
        // records and the marker, each header's 92 bytes, each array.
        let regions = [
            (446, 66),
            (block, 92),
            (clean.primary_array_at(), 16384),
            (clean.backup_array_at(), 16384),
            (clean.last() as usize * block, 92),
        ];
        let damage = random.below(4);
        for _ in 0..damage {
            let (start, len) = regions[random.below(5) as usize];
            let at = start + random.below(len as u64) as usize;
            image.bytes[at] ^= 1 + random.below(255) as u8;
        }
        let changed = |(start, len): (usize, usize)| {
            image.bytes[start..start + len] != clean.bytes[start..start + len]
        };
        let mbr_hit = changed(regions[0]);
        let primary_hit = changed(regions[1]) || changed(regions[2]);
        let backup_hit = changed(regions[3]) || changed(regions[4]);
        let (outcome, _, buffer) = drive(&image, 16384);
        if let Outcome::Found(table) = outcome {
            assert_sound(&table.header, &buffer, &image.disk());
            assert_eq!(table.copy == TableCopy::Primary, table.primary.is_ok());
            let names: Vec<String> = table
                .partitions(&buffer)
                .map(|p| p.name.to_string())
                .collect();
            assert_eq!(names, ["one", "two"]);
        }
        if mbr_hit {
            continue;
        }
        match (primary_hit, backup_hit, outcome) {
            (false, b, Outcome::Found(t)) => {
                assert_eq!(t.copy, TableCopy::Primary);
                assert_eq!(t.backup.is_ok(), !b, "{t:?}");
            }
            (true, false, Outcome::Found(t)) => {
                assert_eq!(t.copy, TableCopy::Backup);
                assert!(t.primary.is_err() && t.backup.is_ok());
            }
            (true, true, Outcome::Damaged { .. }) => {}
            (p, b, o) => panic!("primary damaged {p}, backup damaged {b}: {o:?}"),
        }
    }
}

#[test]
fn a_reader_fed_random_blocks_ends_without_panicking() {
    let mut random = Random(0x1357_9BDF_2468_ACE0);
    let mut buffer = vec![0u8; 16384];
    for round in 0..3000 {
        let disk = if round % 2 == 0 {
            Disk::new(BlockSize::B512, 2048).unwrap()
        } else {
            Disk::new(BlockSize::B4096, 256).unwrap()
        };
        let mut reader = Reader::new(disk, 16384);
        // Block 0 is protective so the reader goes on to the headers, which
        // are random; after that everything is random.
        let mut first = true;
        for _ in 0..8 {
            let Step::Read(blocks) = reader.step() else {
                break;
            };
            let len = (blocks.count * disk.block_size().bytes()) as usize;
            assert!(len <= buffer.len());
            random.fill(&mut buffer[..len]);
            if first {
                buffer[..512].copy_from_slice(&mbr([
                    (0xEE, 1, 100),
                    (0, 0, 0),
                    (0, 0, 0),
                    (0, 0, 0),
                ]));
                first = false;
            }
            reader.give(&buffer[..len]).unwrap();
        }
        assert!(matches!(reader.step(), Step::Done(Outcome::Damaged { .. })));
    }
}
