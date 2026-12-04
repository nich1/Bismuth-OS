//! List short names and read one file from the generated QEMU test volume only.
//! This is a fixed FAT12 subset, not a parser for arbitrary media.
//! The caller supplies copies of individual sectors, never device memory.

#![forbid(unsafe_code)]

use bismuth_elf::place::Fnv1a;
use bismuth_gpt::Guid;

use crate::acpi::Line;

// The unique partition ID, not the data type shared by two GPT entries.
const ID: Guid = Guid::from_fields(
    0xF0E1_D2C3,
    0xB4A5,
    0x4697,
    [0x88, 0x79, 0x6A, 0x5B, 0x4C, 0x3D, 0x2E, 0x1F],
);
const FIRST: u64 = 576;
const SECTORS: u64 = 960;
const FAT_SECTORS: u64 = 3;
const ROOT: u64 = 1 + 2 * FAT_SECTORS;
const DATA: u64 = ROOT + 1;
const MAX_QUOTED: usize = 64;
const MAX_FILE: usize = 1024;

/// Space supplied only by the interactive console. No bytes are visible
/// until the entire file, including the last sector, has been checked.
pub struct Contents {
    bytes: [u8; MAX_FILE],
    ready: usize,
}

#[cfg_attr(not(test), cfg(feature = "nvme-test-console"))]
impl Contents {
    pub fn new() -> Self {
        Self {
            bytes: [0; MAX_FILE],
            ready: 0,
        }
    }

    /// A printable file has no quotes or line breaks. Send it directly to
    /// COM1 without squeezing it into a boot line or the screen replay.
    pub fn write(&self, mut send: impl FnMut(&str)) {
        if self.ready != 0
            && let Ok(text) = core::str::from_utf8(&self.bytes[..self.ready])
        {
            send("BISMUTH KERNEL FILE DATA text=\"");
            send(text);
            send("\"\n");
        }
    }
}

type Sector = [u8; 512];

/// A refusal of the test volume, or failure of the sector reader.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Partition,
    Volume,
    Missing,
    Entry,
    Chain,
    Text,
    Read,
}

impl Error {
    /// Only a validated request name may appear in a refusal.
    pub fn line(self, target: Option<ShortName>) -> Line {
        let mut line = Line::new("BISMUTH KERNEL FILE ERROR: ");
        match self {
            Self::Partition => line.push("expected one test data partition"),
            Self::Volume => line.push("unsupported test volume"),
            Self::Read => line.push("test disk read failed"),
            error => {
                if error != Self::Missing {
                    line.push("invalid ");
                }
                if let Some(name) = target {
                    name.write(&mut line);
                }
                line.push(match error {
                    Self::Missing => " not found",
                    Self::Entry => " entry",
                    Self::Chain => " cluster chain",
                    _ => " text",
                })
            }
        };
        line
    }
}

fn word(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([bytes[at], bytes[at + 1]])
}

// FAT specification, "Boot Sector and BPB". Fix the geometry before
// using the sector constants above. TotSec16 is the only size in use.
fn volume(b: &Sector) -> bool {
    word(b, 11) == 512
        && b[13] == 1
        && word(b, 14) == 1
        && b[16] == 2
        && word(b, 17) == 16
        && u64::from(word(b, 19)) == SECTORS
        && b[21] == 0xf8
        && u64::from(word(b, 22)) == FAT_SECTORS
        && b[28..32] == (FIRST as u32).to_le_bytes()
        && b[32..36] == [0; 4]
        && b[510..] == [0x55, 0xaa]
}

// The controlled images use uppercase short names, padded on the right.
// Keep arbitrary disk bytes out of both the serial and screen output.
fn name_part(field: &[u8]) -> Option<&str> {
    let text = core::str::from_utf8(field).ok()?.trim_end_matches(' ');
    text.bytes()
        .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
        .then_some(text)
}

/// The canonical 8.3 spelling in an eleven-byte FAT directory field.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ShortName([u8; 11]);

impl ShortName {
    pub fn parse(input: &[u8]) -> Option<Self> {
        let mut parts = input.split(|&b| b == b'.');
        let base = parts.next()?;
        let extension = parts.next();
        if !(1..=8).contains(&base.len())
            || extension.is_some_and(|part| !(1..=3).contains(&part.len()))
            || parts.next().is_some()
            || input.contains(&b' ')
        {
            return None;
        }
        let ext = extension.unwrap_or_default();
        name_part(base)?;
        name_part(ext)?;
        let mut field = [b' '; 11];
        field[..base.len()].copy_from_slice(base);
        field[8..8 + ext.len()].copy_from_slice(ext);
        Some(Self(field))
    }

    fn write(self, line: &mut Line) -> bool {
        let (Some(base), Some(ext)) = (name_part(&self.0[..8]), name_part(&self.0[8..])) else {
            return false;
        };
        if base.is_empty() {
            return false;
        }
        line.push(base);
        if !ext.is_empty() {
            line.push(".").push(ext);
        }
        true
    }
}

// List metadata from the root already in memory. No file's size here
// authorizes a read. The named lookup checks its own limits below.
fn list(root: &Sector, index: u32, mut emit: impl FnMut(&Line)) {
    let mut count = 0;
    for entry in root.chunks_exact(32) {
        if entry[0] == 0 {
            break;
        }
        if entry[0] == 0xe5 || entry[11] != 0x20 {
            continue;
        }
        let mut line = Line::new("BISMUTH KERNEL DIR ");
        let mut field = [0; 11];
        field.copy_from_slice(&entry[..11]);
        if !ShortName(field).write(&mut line) {
            continue;
        }
        let size = u32::from_le_bytes([entry[28], entry[29], entry[30], entry[31]]);
        line.push(" bytes=").push_decimal(size.into());
        emit(&line);
        count += 1;
    }
    let mut line = Line::new("BISMUTH KERNEL DIR partition=");
    line.push_decimal(index.into())
        .push(" files=")
        .push_decimal(count);
    emit(&line);
}

// FAT short directory entries. A zero first byte ends the directory,
// even if bytes resembling another live entry follow it.
fn find(root: &Sector, name: ShortName) -> Result<(u64, usize), Error> {
    let mut found = None;
    for entry in root.chunks_exact(32) {
        if entry[0] == 0 {
            break;
        }
        if entry[0] == 0xe5 || entry[..11] != name.0 {
            continue;
        }
        let cluster = u64::from(word(entry, 26));
        let length = u32::from_le_bytes([entry[28], entry[29], entry[30], entry[31]]) as usize;
        if found.is_some()
            || entry[11] != 0x20
            || word(entry, 20) != 0
            || !(2..2 + SECTORS - DATA).contains(&cluster)
            || !(1..=MAX_FILE).contains(&length)
        {
            return Err(Error::Entry);
        }
        found = Some((cluster, length));
    }
    found.ok_or(Error::Missing)
}

// FAT12 packs two entries into three bytes. Read both bytes of the
// selected entry even when they straddle a sector boundary.
fn fat_entry(
    start: u64,
    cluster: u64,
    sector: &mut Sector,
    get: &mut impl FnMut(u64, &mut Sector) -> Result<(), Error>,
) -> Result<u16, Error> {
    let offset = cluster + cluster / 2;
    let block = offset / 512;
    let at = (offset % 512) as usize;
    get(start + block, sector)?;
    let low = sector[at];
    let high = if at == 511 {
        get(start + block + 1, sector)?;
        sector[0]
    } else {
        sector[at + 1]
    };
    let packed = u16::from_le_bytes([low, high]);
    Ok(if cluster.is_multiple_of(2) {
        packed & 0xfff
    } else {
        packed >> 4
    })
}

/// Select by GPT identifier and check the entire extent before the first
/// read. Locations below are partition-relative until the call to read.
pub fn access(
    target: Option<ShortName>,
    mut contents: Option<&mut Contents>,
    entries: impl Iterator<Item = (u32, Guid, u64, u64)>,
    blocks: u64,
    emit: impl FnMut(&Line),
    mut read: impl FnMut(u64, &mut Sector) -> Result<(), Error>,
) -> Result<Option<Line>, Error> {
    if let Some(data) = contents.as_deref_mut() {
        data.ready = 0;
    }
    let mut matching = entries.filter(|e| e.1 == ID);
    let (index, _, first, last) = matching.next().ok_or(Error::Partition)?;
    if matching.next().is_some() || first != FIRST || last != FIRST + SECTORS - 1 || last >= blocks
    {
        return Err(Error::Partition);
    }
    let mut get = |relative: u64, sector: &mut Sector| {
        let address = first
            .checked_add(relative)
            .filter(|&a| a <= last)
            .ok_or(Error::Partition)?;
        read(address, sector)
    };
    let mut sector = [0; 512];
    get(0, &mut sector)?;
    if !volume(&sector) {
        return Err(Error::Volume);
    }
    get(ROOT, &mut sector)?;
    list(&sector, index, emit);
    let Some(name) = target else {
        return Ok(None);
    };
    let (cluster, length) = find(&sector, name)?;
    // Validate the entire bounded chain in both FATs before reading data.
    let mut link = |at| {
        let a = fat_entry(1, at, &mut sector, &mut get)?;
        let b = fat_entry(1 + FAT_SECTORS, at, &mut sector, &mut get)?;
        if a != b {
            return Err(Error::Chain);
        }
        Ok(u64::from(a))
    };
    let next = link(cluster)?;
    let tail = if length > 512 {
        if next == cluster || !(2..2 + SECTORS - DATA).contains(&next) || link(next)? < 0xff8 {
            return Err(Error::Chain);
        }
        Some(next)
    } else {
        if next < 0xff8 {
            return Err(Error::Chain);
        }
        None
    };

    let mut line = Line::new("BISMUTH KERNEL FILE partition=");
    line.push_decimal(index.into()).push(" name=");
    name.write(&mut line);
    line.push(" bytes=").push_decimal(length as u64);
    let mut hash = Fnv1a::new();
    let mut remaining = length;
    for at in core::iter::once(cluster).chain(tail) {
        get(DATA + at - 2, &mut sector)?;
        let bytes = &sector[..remaining.min(512)];
        if !bytes
            .iter()
            .all(|&b| (0x20..=0x7e).contains(&b) && b != b'"')
        {
            return Err(Error::Text);
        }
        if length <= MAX_QUOTED {
            line.push(" text=\"")
                .push(core::str::from_utf8(bytes).map_err(|_| Error::Text)?)
                .push("\"");
        } else {
            hash.add(bytes);
            if let Some(data) = contents.as_deref_mut() {
                let offset = length - remaining;
                data.bytes[offset..offset + bytes.len()].copy_from_slice(bytes);
            }
        }
        remaining -= bytes.len();
    }
    if length > MAX_QUOTED {
        line.push(" fnv1a=").push_hex(hash.value());
        if let Some(data) = contents {
            data.ready = length;
        }
    }
    Ok(Some(line))
}

#[cfg(test)]
mod tests {
    use super::*;

    const PART: (u32, Guid, u64, u64) = (1, ID, 576, 1535);

    // Independent of the boot image writer. Make a cluster chain of
    // length one and poison all the bytes beyond the declared text.
    fn image(cluster: u16, slot: usize, text: &[u8]) -> Vec<Sector> {
        let mut disk = vec![[0; 512]; 960];
        let b = &mut disk[0];
        b[11..24].copy_from_slice(&[0, 2, 1, 1, 0, 2, 16, 0, 192, 3, 248, 3, 0]);
        b[28..32].copy_from_slice(&576u32.to_le_bytes());
        b[510..].copy_from_slice(&[0x55, 0xaa]);
        for copy in [1, 4] {
            disk[copy][..3].copy_from_slice(&[0xf8, 0xff, 0xff]);
            let at = usize::from(cluster) * 3 / 2;
            let bytes = if cluster.is_multiple_of(2) {
                [0xff, 0x0f]
            } else {
                [0xf0, 0xff]
            };
            for (i, byte) in bytes.into_iter().enumerate() {
                disk[copy + (at + i) / 512][(at + i) % 512] = byte;
            }
        }
        for entry in disk[7].chunks_exact_mut(32).take(slot) {
            entry[0] = 0xe5;
        }
        let entry = &mut disk[7][slot * 32..][..32];
        entry[..11].copy_from_slice(b"HELLO   TXT");
        entry[11] = 0x20;
        entry[26..28].copy_from_slice(&cluster.to_le_bytes());
        entry[28..].copy_from_slice(&(text.len() as u32).to_le_bytes());
        let data = &mut disk[6 + usize::from(cluster)];
        data.fill(0xff);
        data[..text.len()].copy_from_slice(text);
        disk
    }

    fn run(disk: &[Sector]) -> (Result<String, Error>, Vec<u64>) {
        observe(disk, |_| {})
    }

    fn observe(disk: &[Sector], emit: impl FnMut(&Line)) -> (Result<String, Error>, Vec<u64>) {
        selected(disk, b"HELLO.TXT", emit)
    }

    fn selected(
        disk: &[Sector],
        name: &[u8],
        emit: impl FnMut(&Line),
    ) -> (Result<String, Error>, Vec<u64>) {
        let mut reads = Vec::new();
        let result = access(
            Some(ShortName::parse(name).unwrap()),
            None,
            [(0, Guid::ZERO, 64, 575), PART].into_iter(),
            2048,
            emit,
            |at, bytes| {
                assert!((576..=1535).contains(&at));
                reads.push(at);
                *bytes = disk[at as usize - 576];
                Ok(())
            },
        );
        (result.map(|line| line.unwrap().as_str().to_owned()), reads)
    }

    #[test]
    fn selected_name_uses_all_eleven_bytes_and_the_matching_data() {
        let mut disk = image(19, 3, b"changed");
        disk[7][96..107].copy_from_slice(b"REPORT_9DAT");
        let (result, reads) = selected(&disk, b"REPORT_9.DAT", |_| {});
        assert_eq!(
            result.unwrap(),
            "BISMUTH KERNEL FILE partition=1 name=REPORT_9.DAT bytes=7 text=\"changed\""
        );
        assert_eq!(reads, [576, 583, 577, 580, 601]);
        for name in [b"REPORT_9.DAX", b"REPORT_8.DAT"] {
            assert_eq!(
                selected(&disk, name, |_| {}),
                (Err(Error::Missing), vec![576, 583])
            );
        }
        disk[7].copy_within(96..128, 128);
        assert_eq!(
            selected(&disk, b"REPORT_9.DAT", |_| {}).0,
            Err(Error::Entry)
        );
        disk[7][96] = 0;
        assert_eq!(
            selected(&disk, b"REPORT_9.DAT", |_| {}).0,
            Err(Error::Missing)
        );
        disk[7][96] = 0xe5;
        disk[7][128] = 0xe5;
        assert_eq!(
            selected(&disk, b"REPORT_9.DAT", |_| {}).0,
            Err(Error::Missing)
        );
    }

    #[test]
    fn renamed_two_cluster_file_keeps_length_chain_and_content_checks() {
        let mut disk = chain(513);
        let original = run(&disk).0.unwrap();
        disk[7][..11].copy_from_slice(b"LOG        ");
        let read = |disk: &[Sector]| selected(disk, b"LOG", |_| {}).0;
        assert_eq!(read(&disk).unwrap(), original.replace("HELLO.TXT", "LOG"));
        let refused = |error: Error| error.line(ShortName::parse(b"LOG")).as_str().to_owned();
        disk[14][0] = 0;
        assert_eq!(read(&disk), Err(Error::Text));
        assert_eq!(
            refused(Error::Text),
            "BISMUTH KERNEL FILE ERROR: invalid LOG text"
        );
        disk[4][12] = 0;
        assert_eq!(read(&disk), Err(Error::Chain));
        assert_eq!(
            refused(Error::Chain),
            "BISMUTH KERNEL FILE ERROR: invalid LOG cluster chain"
        );
        disk[7][28..32].copy_from_slice(&1025u32.to_le_bytes());
        assert_eq!(read(&disk), Err(Error::Entry));
        assert_eq!(
            refused(Error::Entry),
            "BISMUTH KERNEL FILE ERROR: invalid LOG entry"
        );
    }

    #[test]
    fn listing_stops_after_the_root_even_when_the_payload_is_invalid() {
        let disk = image(5, 0, &[0xff]);
        let mut lines = Vec::new();
        let mut reads = Vec::new();
        let result = access(
            None,
            None,
            [PART].into_iter(),
            1536,
            |line| lines.push(line.as_str().to_owned()),
            |at, bytes| {
                reads.push(at);
                *bytes = disk[at as usize - 576];
                Ok(())
            },
        );
        assert!(matches!(result, Ok(None)));
        assert_eq!(reads, [576, 583]);
        assert_eq!(
            lines,
            [
                "BISMUTH KERNEL DIR HELLO.TXT bytes=1",
                "BISMUTH KERNEL DIR partition=1 files=1"
            ]
        );
        assert_eq!(run(&disk).0, Err(Error::Text));
    }

    fn put(root: &mut Sector, slot: usize, name: &[u8; 11], attr: u8, size: u32) {
        let entry = &mut root[slot * 32..][..32];
        entry[..11].copy_from_slice(name);
        entry[11] = attr;
        entry[28..].copy_from_slice(&size.to_le_bytes());
    }

    #[test]
    fn directory_lists_regular_names_and_sizes_in_disk_order_without_extra_reads() {
        let mut disk = image(5, 2, b"hello");
        let root = &mut disk[7];
        put(root, 0, b"Z9         ", 0x20, 0);
        put(root, 1, b"\xe5ELETED TXT", 0x20, 7);
        put(root, 3, b"FOLDER     ", 0x10, 0);
        put(root, 4, b"LABEL      ", 8, 0);
        put(root, 5, b"LONGNAME   ", 15, 0);
        put(root, 6, b"BAD\n    TXT", 0x20, 1);
        put(root, 7, b"ABCDEFGHXYZ", 0x20, u32::MAX);
        put(root, 9, b"STALE   TXT", 0x20, 1);
        let mut lines = Vec::new();
        let (file, reads) = observe(&disk, |line| lines.push(line.as_str().to_owned()));
        assert_eq!(
            lines,
            [
                "BISMUTH KERNEL DIR Z9 bytes=0",
                "BISMUTH KERNEL DIR HELLO.TXT bytes=5",
                "BISMUTH KERNEL DIR ABCDEFGH.XYZ bytes=4294967295",
                "BISMUTH KERNEL DIR partition=1 files=3",
            ]
        );
        assert!(file.unwrap().ends_with("text=\"hello\""));
        assert_eq!(reads, [576, 583, 577, 580, 587]);
    }

    #[test]
    fn directory_uses_the_partition_number_and_only_controlled_short_names() {
        let mut root = [0; 512];
        put(&mut root, 0, b"        TXT", 0x20, 99);
        put(&mut root, 1, b"A B     TXT", 0x20, 98);
        put(&mut root, 2, b"LOWER   txt", 0x20, 97);
        put(&mut root, 3, b"NOPE    \xff  ", 0x20, 96);
        put(&mut root, 4, b"X-_0    A2 ", 0x20, 0x04030201);
        let mut lines = Vec::new();
        list(&root, 42, |line| lines.push(line.as_str().to_owned()));
        assert_eq!(
            lines,
            [
                "BISMUTH KERNEL DIR X-_0.A2 bytes=67305985",
                "BISMUTH KERNEL DIR partition=42 files=1",
            ]
        );
    }

    #[test]
    fn directory_reports_empty_and_reaches_the_last_slot() {
        let mut disk = image(2, 15, b"x");
        let mut lines = Vec::new();
        let (file, _) = observe(&disk, |line| lines.push(line.as_str().to_owned()));
        assert!(file.is_ok());
        assert_eq!(
            lines,
            [
                "BISMUTH KERNEL DIR HELLO.TXT bytes=1",
                "BISMUTH KERNEL DIR partition=1 files=1",
            ]
        );
        disk[7][0] = 0;
        lines.clear();
        assert_eq!(
            observe(&disk, |line| lines.push(line.as_str().to_owned())),
            (Err(Error::Missing), vec![576, 583])
        );
        assert_eq!(lines, ["BISMUTH KERNEL DIR partition=1 files=0"]);
    }

    #[test]
    fn directory_position_cluster_and_text_come_from_the_disk() {
        for (cluster, slot, text, addresses) in [
            (2, 0, "A", vec![576, 583, 577, 580, 584]),
            (5, 4, "Other bytes", vec![576, 583, 577, 580, 587]),
            (341, 8, "split", vec![576, 583, 577, 578, 580, 581, 923]),
            (953, 15, "last", vec![576, 583, 579, 582, 1535]),
        ] {
            let (line, reads) = run(&image(cluster, slot, text.as_bytes()));
            assert_eq!(
                line.unwrap(),
                format!(
                    "BISMUTH KERNEL FILE partition=1 name=HELLO.TXT bytes={} text=\"{text}\"",
                    text.len()
                )
            );
            assert_eq!(reads, addresses);
        }
        let (line, _) = run(&image(8, 2, &[b'!'; 64]));
        assert!(line.unwrap().ends_with(&format!("\"{}\"", "!".repeat(64))));
    }

    #[test]
    fn no_sector_is_requested_on_a_wrong_or_ambiguous_extent() {
        for (entries, blocks) in [
            (vec![], 2048),
            (vec![PART, PART], 2048),
            (vec![(1, Guid::ZERO, 576, 1535)], 2048),
            (vec![(1, ID, 575, 1535)], 2048),
            (vec![(1, ID, 576, 1534)], 2048),
            (vec![(1, ID, u64::MAX, 0)], u64::MAX),
            (vec![PART], 1535),
        ] {
            assert_eq!(
                access(
                    ShortName::parse(b"HELLO.TXT"),
                    None,
                    entries.into_iter(),
                    blocks,
                    |_| panic!("unexpected listing"),
                    |_, _| panic!("unexpected read")
                )
                .err(),
                Some(Error::Partition)
            );
        }
    }

    #[test]
    fn unsupported_volume_fields_stop_after_the_boot_sector() {
        for at in [
            11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 28, 31, 32, 35, 510, 511,
        ] {
            let mut disk = image(5, 0, b"x");
            disk[0][at] ^= 1;
            assert_eq!(run(&disk), (Err(Error::Volume), vec![576]), "byte {at}");
        }
    }

    #[test]
    fn directory_end_deletions_and_duplicates_are_respected() {
        let mut disk = image(5, 1, b"x");
        disk[7][0] = 0;
        assert_eq!(run(&disk), (Err(Error::Missing), vec![576, 583]));
        assert_eq!(
            Error::Missing.line(ShortName::parse(b"HELLO.TXT")).as_str(),
            "BISMUTH KERNEL FILE ERROR: HELLO.TXT not found"
        );
        disk[7].copy_within(32..64, 0);
        assert_eq!(run(&disk).0, Err(Error::Entry));
        disk[7][0] = b'X';
        disk[7][32] = 0xe5;
        assert_eq!(run(&disk).0, Err(Error::Missing));
    }

    #[test]
    fn only_the_bounded_regular_short_file_is_accepted() {
        for (at, value) in [
            (11, 0x10),
            (11, 8),
            (11, 15),
            (20, 1),
            (21, 1),
            (26, 0),
            (26, 1),
            (27, 4),
            (28, 0),
            (29, 4),
            (31, 1),
        ] {
            let mut disk = image(5, 0, b"x");
            disk[7][at] = value;
            assert_eq!(run(&disk), (Err(Error::Entry), vec![576, 583]));
        }
        let mut outside = image(953, 0, b"x");
        outside[7][26..28].copy_from_slice(&954u16.to_le_bytes());
        assert_eq!(run(&outside).0, Err(Error::Entry));
        for bad in [b'\n', b'"', 0x7f, 0xff] {
            assert_eq!(run(&image(5, 0, &[bad])).0, Err(Error::Text));
        }
    }

    #[test]
    fn both_fat_entries_must_agree_on_end_of_chain_before_reading_data() {
        for (first, second, valid) in [
            (0xff8, 0xff8, true),
            (0xff7, 0xff7, false),
            (0xfff, 0xff8, false),
            (0, 0, false),
            (7, 7, false),
            (0xfff, 7, false),
            (7, 0xfff, false),
        ] {
            let mut disk = image(2, 0, b"x");
            for (n, value) in [(1, first as u16), (4, second as u16)] {
                disk[n][3..5].copy_from_slice(&value.to_le_bytes());
            }
            let (result, reads) = run(&disk);
            if valid {
                assert!(result.is_ok());
            } else {
                assert_eq!(result, Err(Error::Chain));
                assert_eq!(reads, [576, 583, 577, 580]);
            }
        }
    }

    // Even clusters 2 and 8. The sector between them and the slack after
    // the declared text must never contribute to the result.
    fn chain(length: usize) -> Vec<Sector> {
        let mut disk = image(2, 0, &[b'A'; 512]);
        disk[7][28..32].copy_from_slice(&(length as u32).to_le_bytes());
        for copy in [1, 4] {
            disk[copy][3..5].copy_from_slice(&8u16.to_le_bytes());
            disk[copy][12..14].copy_from_slice(&0xff8u16.to_le_bytes());
        }
        disk[14].fill(0xff);
        disk[14][..length - 512].fill(b'B');
        disk
    }

    #[test]
    fn console_prints_only_complete_long_files_and_does_not_reread_them() {
        let mut data = Contents::new();
        for length in [1024, 64, 65, 512, 513] {
            let disk = if length <= 512 {
                image(2, 0, &vec![b'A'; length])
            } else {
                chain(length)
            };
            let (header, reads) = run(&disk);
            let mut seen = Vec::new();
            let result = access(
                ShortName::parse(b"HELLO.TXT"),
                Some(&mut data),
                [PART].into_iter(),
                1536,
                |_| {},
                |at, bytes| {
                    seen.push(at);
                    *bytes = disk[at as usize - 576];
                    Ok(())
                },
            );
            assert_eq!(result.unwrap().unwrap().as_str(), header.unwrap());
            assert_eq!(seen, reads);
            let mut serial = String::new();
            data.write(|s| serial.push_str(s));
            if length == 64 {
                assert!(serial.is_empty());
            } else {
                let text = "A".repeat(length.min(512)) + &"B".repeat(length.saturating_sub(512));
                assert_eq!(
                    serial,
                    format!("BISMUTH KERNEL FILE DATA text=\"{text}\"\n")
                );
            }
        }
    }

    #[test]
    fn no_partial_or_previous_console_text_survives_a_failed_request() {
        let mut data = Contents::new();
        let read = |data: &mut Contents, disk: &[Sector], fail| {
            access(
                ShortName::parse(b"HELLO.TXT"),
                Some(data),
                [PART].into_iter(),
                1536,
                |_| {},
                |at, bytes| {
                    if fail && at == 590 {
                        return Err(Error::Read);
                    }
                    *bytes = disk[at as usize - 576];
                    Ok(())
                },
            )
        };
        for error in [Error::Read, Error::Text, Error::Chain, Error::Missing] {
            let mut disk = chain(520);
            assert!(read(&mut data, &disk, false).unwrap().is_some());
            assert_eq!(data.ready, 520);
            match error {
                Error::Text => disk[14][7] = b'"',
                Error::Chain => disk[4][12] = 0,
                Error::Missing => disk[7][0] = 0,
                _ => {}
            }
            assert_eq!(
                read(&mut data, &disk, error == Error::Read).err(),
                Some(error)
            );
            data.write(|_| panic!("published text after {error:?}"));
        }
    }

    #[test]
    fn checksum_covers_exactly_the_declared_bytes_in_chain_order() {
        for length in [64, 65, 512, 513, 1024] {
            let mut disk = if length <= 512 {
                image(2, 0, &vec![b'A'; length])
            } else {
                chain(length)
            };
            let (line, reads) = run(&disk);
            let line = line.unwrap();
            if length == 64 {
                assert!(line.ends_with(&format!(" text=\"{}\"", "A".repeat(64))));
                continue;
            }
            let expected = std::iter::repeat_n(b'A', length.min(512))
                .chain(std::iter::repeat_n(b'B', length.saturating_sub(512)))
                .fold(0xcbf29ce484222325u64, |h, b| {
                    (h ^ u64::from(b)).wrapping_mul(0x100000001b3)
                });
            assert!(line.ends_with(&format!(" bytes={length} fnv1a={expected:#x}")));
            if length > 512 {
                assert_eq!(reads, [576, 583, 577, 580, 577, 580, 584, 590]);
                for (sector, at) in [(8, 511), (14, length - 513)] {
                    disk[sector][at] ^= 2;
                    assert_ne!(run(&disk).0.unwrap(), line);
                    disk[sector][at] ^= 2;
                }
                disk[14][length - 513] = 0;
                assert_eq!(run(&disk).0, Err(Error::Text));
            }
        }
    }

    #[test]
    fn both_links_must_agree_and_end_at_the_second_cluster_before_data() {
        for (offset, first, second) in [
            (3, 0u16, 0u16),
            (3, 1, 1),
            (3, 2, 2),
            (3, 954, 954),
            (3, 0xfff, 0xfff),
            (3, 8, 9),
            (12, 2, 2),
            (12, 9, 9),
            (12, 0xff7, 0xff7),
            (12, 0xff8, 0xfff),
        ] {
            let mut disk = chain(513);
            for (copy, value) in [(1, first), (4, second)] {
                disk[copy][offset..offset + 2].copy_from_slice(&value.to_le_bytes());
            }
            let (result, reads) = run(&disk);
            assert_eq!(result, Err(Error::Chain));
            assert!(reads.iter().all(|&at| at < 584));
        }
    }
    #[test]
    fn failed_reads_stop_immediately() {
        let disk = chain(513);
        for fail in 0..8 {
            let mut calls = 0;
            let mut listing = Vec::new();
            let result = access(
                ShortName::parse(b"HELLO.TXT"),
                None,
                [PART].into_iter(),
                1536,
                |line| listing.push(line.as_str().to_owned()),
                |at, bytes| {
                    calls += 1;
                    if calls == fail + 1 {
                        return Err(Error::Read);
                    }
                    *bytes = disk[at as usize - 576];
                    Ok(())
                },
            );
            assert_eq!(result.err(), Some(Error::Read));
            assert_eq!(calls, fail + 1);
            assert_eq!(listing.len(), if fail < 2 { 0 } else { 2 });
        }
    }
}
