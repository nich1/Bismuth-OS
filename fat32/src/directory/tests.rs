use super::*;

const DATA: u32 = 32 + 512;
type Sector = [u8; 512];
struct Disk {
    root: Sector,
    tail: Sector,
    child: Sector,
    link: u32,
    fail: Option<u32>,
}

fn entry(name: &[u8; 11], attr: u8, cluster: u32, size: u32) -> [u8; 32] {
    let mut e = [0; 32];
    e[..11].copy_from_slice(name);
    e[11] = attr;
    e[20..22].copy_from_slice(&cluster.to_le_bytes()[2..]);
    e[26..28].copy_from_slice(&cluster.to_le_bytes()[..2]);
    e[28..].copy_from_slice(&size.to_le_bytes());
    e
}

fn long(n: u8, checksum: u8, units: &[u16]) -> [u8; 32] {
    let mut e = [0; 32];
    e[0] = n;
    e[11] = 15;
    e[13] = checksum;
    for (i, offset) in [1, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30]
        .into_iter()
        .enumerate()
    {
        let value = if i == units.len() {
            0
        } else {
            units.get(i).copied().unwrap_or(0xffff)
        };
        e[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
    }
    e
}

impl Disk {
    fn new() -> Self {
        let mut root = [0; 512];
        for slot in root.chunks_exact_mut(32) {
            slot[0] = 0xe5;
        }
        root[..32].copy_from_slice(&entry(b"VOLUME     ", 8, 0, 0));
        let mut tail = [0; 512];
        let name = b"FOLDER~1   ";
        let sum = name
            .iter()
            .fold(0u8, |s, b| s.rotate_right(1).wrapping_add(*b));
        // The two halves of the surrogate pair are in different clusters.
        let mut units = [0; 16];
        for (i, u) in "Long folder 🙂xy".encode_utf16().enumerate() {
            units[i] = u;
        }
        root[480..].copy_from_slice(&long(0x42, sum, &units[13..]));
        tail[..32].copy_from_slice(&long(1, sum, &units[..13]));
        tail[32..64].copy_from_slice(&entry(name, 16, 3, 0));
        let mut child = [0; 512];
        child[..32].copy_from_slice(&entry(b".          ", 16, 3, 0));
        child[32..64].copy_from_slice(&entry(b"..         ", 16, 0, 0));
        child[64..96].copy_from_slice(&entry(b"FILE    BIN", 32, 6, 123));
        child[96..128].copy_from_slice(&entry(b"EMPTY      ", 0, 0, 0));
        Self {
            root,
            tail,
            child,
            link: 5,
            fail: None,
        }
    }
    fn mount(self) -> Volume<Self> {
        Volume::mount(self).unwrap()
    }
}

impl Blocks for Disk {
    fn sectors(&self) -> u64 {
        u64::from(DATA + 65534)
    }
    fn read(&mut self, sector: u32, out: &mut Sector) -> Result<(), Error> {
        if self.fail == Some(sector) {
            return Err(Error::Io);
        }
        out.fill(0);
        match sector {
            0 => {
                out[11..13].copy_from_slice(&512u16.to_le_bytes());
                out[13] = 1;
                out[14] = 32;
                out[16] = 1;
                out[21] = 0xf8;
                out[32..36].copy_from_slice(&(self.sectors() as u32).to_le_bytes());
                out[36..40].copy_from_slice(&512u32.to_le_bytes());
                out[44] = 2;
                out[510..].copy_from_slice(&[0x55, 0xaa]);
            }
            32 => {
                for (slot, value) in out.chunks_exact_mut(4).zip([
                    0xffffff8, 0xfffffff, self.link, 0xfffffff, 0, 0xfffffff, 0xfffffff,
                ]) {
                    slot.copy_from_slice(&value.to_le_bytes());
                }
            }
            DATA => *out = self.root,
            n if n == DATA + 3 => *out = self.tail,
            n if n == DATA + 1 => *out = self.child,
            _ => panic!("unexpected sector {sector}"),
        }
        Ok(())
    }
}

#[test]
fn fragmented_long_name_and_exact_alias() {
    let mut volume = Disk::new().mount();
    let mut count = 0;
    volume
        .list(2, |e| {
            assert_eq!(
                (e.name, e.alias, e.node),
                ("Long folder 🙂xy", "FOLDER~1", Node::Directory(3))
            );
            count += 1;
            Ok(true)
        })
        .unwrap();
    assert_eq!(count, 1);
    assert_eq!(volume.lookup("/"), Ok(Node::Directory(2)));
    assert_eq!(
        volume.open("/Long folder 🙂xy/FILE.BIN"),
        Ok(File {
            first: 6,
            size: 123
        })
    );
    assert_eq!(
        volume.open("/FOLDER~1/EMPTY"),
        Ok(File { first: 0, size: 0 })
    );
    assert_eq!(volume.open("/FOLDER~1"), Err(Error::IsDirectory));
    assert_eq!(volume.lookup("/FOLDER~1/EMPTY/a"), Err(Error::NotDirectory));
    assert_eq!(volume.lookup("/folder~1"), Err(Error::NotFound));
    assert_eq!(volume.lookup("/FOLDER~1/file.bin"), Err(Error::NotFound));
}

#[test]
fn bad_paths_and_directory_cycles() {
    let mut v = Disk::new().mount();
    for path in [
        "",
        "a",
        "//",
        "/FOLDER~1/",
        "/./a",
        "/..",
        "/a\\b",
        "/a\0",
        "/a?",
        "/a.",
        "/a ",
    ] {
        assert_eq!(v.lookup(path), Err(Error::Path), "{path:?}");
    }
    let mut d = Disk::new();
    d.tail[32 + 26] = 2;
    assert_eq!(d.mount().lookup("/FOLDER~1"), Err(Error::Directory));
    let mut d = Disk::new();
    d.child[128..160].copy_from_slice(&entry(b"BACK       ", 16, 2, 0));
    assert_eq!(d.mount().lookup("/FOLDER~1/BACK"), Err(Error::Directory));
}

#[test]
fn list_stops_and_propagates_errors() {
    let mut v = Disk::new().mount();
    let mut count = 0;
    v.list(3, |e| {
        count += 1;
        assert_eq!(e.name, "FILE.BIN");
        Ok(false)
    })
    .unwrap();
    assert_eq!(count, 1);
    assert_eq!(v.list(3, |_| Err(Error::Cancelled)), Err(Error::Cancelled));
    let mut d = Disk::new();
    d.fail = Some(DATA + 3);
    assert_eq!(d.mount().lookup("/MISSING"), Err(Error::Io));
    for link in [0, 1, 2, 0xffffff7, 65536] {
        let mut d = Disk::new();
        d.link = link;
        assert_eq!(d.mount().lookup("/FOLDER~1"), Err(Error::Chain));
    }
}

#[test]
fn malformed_long_runs_never_fall_back_to_alias() {
    for (offset, value) in [
        (0, 0),
        (0, 0xe5),
        (0, 2),
        (0, 0x41),
        (0, 0x81),
        (12, 1),
        (13, 0),
        (26, 1),
        (27, 1),
        (1, 0),
        (31, 0),
        (32, b'X'),
    ] {
        let mut d = Disk::new();
        d.tail[offset] = value;
        assert_eq!(
            d.mount().lookup("/FOLDER~1"),
            Err(Error::Name),
            "{offset} {value}"
        );
    }
    for (offset, value) in [
        (0, 0x40),
        (0, 0x55),
        (0, 2),
        (0, 0x62),
        (0, 0xc2),
        (2, 0),
        (9, 1),
        (7, 1),
        (13, 0),
    ] {
        let mut d = Disk::new();
        d.root[480 + offset] = value;
        assert_eq!(
            d.mount().lookup("/FOLDER~1"),
            Err(Error::Name),
            "{offset} {value}"
        );
    }
    let mut d = Disk::new();
    d.link = 0xfffffff;
    assert_eq!(d.mount().lookup("/FOLDER~1"), Err(Error::Name));
}

#[test]
fn duplicate_and_malformed_short_entries() {
    let mut d = Disk::new();
    d.tail[64..96].copy_from_slice(&entry(b"FOLDER~1   ", 32, 6, 123));
    assert_eq!(d.mount().lookup("/FOLDER~1"), Err(Error::Ambiguous));
    for (offset, value, error) in [
        (0, 0x80, Error::Unsupported),
        (0, b' ', Error::Name),
        (2, b' ', Error::Name),
        (8, b'+', Error::Name),
        (11, 0x40, Error::Unsupported),
        (12, 8, Error::Unsupported),
        (26, 0, Error::Directory),
    ] {
        let mut d = Disk::new();
        d.child[64 + offset] = value;
        assert_eq!(
            d.mount().lookup("/FOLDER~1/FILE.BIN"),
            Err(error),
            "{offset} {value}"
        );
    }
}
extern crate std;

#[test]
fn exact_lengths_and_longest_utf8_encoding() {
    // Construct a run with the high ordinal first, ending at the alias.
    for len in [1usize, 12, 13, 14, 26, 247, 255, 256, 260] {
        let mut d = Disk::new();
        let checksum = d.tail[13];
        let alias = entry(b"FOLDER~1   ", 16, 3, 0);
        let units = [0x4e00; 260];
        let mut slots = d
            .root
            .chunks_exact_mut(32)
            .chain(d.tail.chunks_exact_mut(32));
        for i in (0..len.div_ceil(13)).rev() {
            let ord = (i + 1) as u8 | if (i + 1) * 13 >= len { 0x40 } else { 0 };
            slots.next().unwrap().copy_from_slice(&long(
                ord,
                checksum,
                &units[i * 13..len.min((i + 1) * 13)],
            ));
        }
        slots.next().unwrap().copy_from_slice(&alias);
        slots.next().unwrap().fill(0);
        let mut v = d.mount();
        let path = std::format!("/{}", "一".repeat(len));
        if len <= 255 {
            assert_eq!(v.lookup(&path), Ok(Node::Directory(3)), "{len}");
        } else {
            assert_eq!(v.lookup(&path), Err(Error::Limit));
            assert_eq!(v.lookup("/FOLDER~1"), Err(Error::Name));
        }
    }
}

#[test]
fn exact_path_depth_and_byte_limits() {
    struct Nested;
    impl Blocks for Nested {
        fn sectors(&self) -> u64 {
            Disk::new().sectors()
        }
        fn read(&mut self, sector: u32, out: &mut Sector) -> Result<(), Error> {
            match sector {
                0 => return Disk::new().read(0, out),
                32 => out.fill(0xff),
                DATA.. => {
                    out.fill(0);
                    out[..32].copy_from_slice(&entry(b"D          ", 16, sector - DATA + 3, 0));
                }
                _ => panic!("unexpected sector"),
            }
            Ok(())
        }
    }
    let mut v = Volume::mount(Nested).unwrap();
    assert_eq!(v.lookup(&"/D".repeat(64)), Ok(Node::Directory(66)));
    assert_eq!(v.lookup(&"/D".repeat(65)), Err(Error::Limit));
    assert_eq!(v.lookup(&"/".repeat(64 * 766 + 1)), Err(Error::Limit));
    assert_eq!(
        v.lookup(&std::format!("/{}", "🙂".repeat(128))),
        Err(Error::Limit)
    );
}

#[test]
fn directory_fields_and_pending_runs() {
    for (attr, cluster, size) in [
        (16, 1, 0),
        (16, 65536, 0),
        (16, 3, 1),
        (24, 3, 0),
        (32, 1, 1),
        (32, 65536, 1),
        (32, 3, 0),
    ] {
        let mut d = Disk::new();
        d.child[..32].copy_from_slice(&entry(b"OTHER      ", attr, cluster, size));
        assert_eq!(d.mount().lookup("/FOLDER~1/EMPTY"), Err(Error::Directory));
    }
    for (offset, value) in [
        (0, 5),
        (0, b'a'),
        (0, 127),
        (0, b'*'),
        (11, 128),
        (20, 1),
        (21, 1),
        (27, 1),
        (29, 1),
        (30, 1),
        (31, 1),
    ] {
        let mut d = Disk::new();
        d.child[64 + offset] = value;
        let result = d.mount().open("/FOLDER~1/FILE.BIN");
        match offset {
            0 | 11 => assert!(matches!(result, Err(Error::Unsupported | Error::Name))),
            20 | 21 => assert_eq!(result, Err(Error::Directory)),
            27 => assert_eq!(result.unwrap().first, 262),
            _ => assert_eq!(result.unwrap().size, 123 + (1 << ((offset - 28) * 8))),
        }
    }
    for (offset, value) in [(1, b'/'), (2, 0), (7, 1), (13, 1)] {
        let mut d = Disk::new();
        d.tail[offset] = value;
        if offset == 2 {
            d.tail[1] = b'*';
        }
        assert_eq!(d.mount().lookup("/FOLDER~1"), Err(Error::Name));
    }
    let mut d = Disk::new();
    d.root[480..].copy_from_slice(&long(0x42, d.tail[13], &[]));
    assert_eq!(d.mount().lookup("/FOLDER~1"), Err(Error::Name));
    let mut d = Disk::new();
    d.tail[..32].copy_from_slice(&entry(b"FOLDER~1   ", 16, 3, 0));
    assert_eq!(d.mount().lookup("/FOLDER~1"), Err(Error::Name));
}

#[test]
fn inclusive_cluster_bounds_and_attribute_bits() {
    // Legal low attribute bits neither make a label a directory nor hide
    // a read-only, hidden or system file. Cover both cluster endpoints.
    for first in [2, 65535] {
        for attr in [1, 2, 4, 7, 0x20, 0x27] {
            let mut d = Disk::new();
            d.root[11] = 9;
            d.child[..32].copy_from_slice(&entry(b"ABCDEFGHXYZ", attr, first, u32::MAX));
            assert_eq!(
                d.mount().open("/FOLDER~1/ABCDEFGH.XYZ"),
                Ok(File {
                    first,
                    size: u32::MAX
                })
            );
        }
    }
    let mut d = Disk::new();
    d.child[..32].copy_from_slice(&entry(b"FINAL      ", 17, 65535, 0));
    assert_eq!(
        d.mount().lookup("/FOLDER~1/FINAL"),
        Ok(Node::Directory(65535))
    );
    for (attr, size) in [(0, 0), (16, 1)] {
        let mut d = Disk::new();
        d.child[..32].copy_from_slice(&entry(b".          ", attr, 3, size));
        assert_eq!(d.mount().lookup("/FOLDER~1/EMPTY"), Err(Error::Directory));
    }
}

#[test]
fn pending_run_cannot_cross_ignored_records() {
    for ignored in [
        entry(b".          ", 16, 3, 0),
        entry(b"..         ", 16, 0, 0),
        entry(b"LABEL      ", 8, 0, 0),
        [0; 32],
        [0xe5; 32],
    ] {
        let mut d = Disk::new();
        d.tail[32..64].copy_from_slice(&ignored);
        assert_eq!(d.mount().lookup("/FOLDER~1"), Err(Error::Name));
    }
}
