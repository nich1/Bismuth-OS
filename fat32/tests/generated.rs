//! Scale checks on synthetic sectors. No disk or guest performance is measured.
use bismuth_fat32::{Blocks, Error, File, Volume, directory::Node};
use std::cell::Cell;

#[test]
fn ten_large_directories_do_not_read_payloads() {
    let reads = Cell::new(0);
    let mut volume = Volume::mount(Tree(&reads)).unwrap();
    for group in 0..10 {
        let Node::Directory(dir) = volume.lookup(&format!("/SET{group}")).unwrap() else {
            panic!()
        };
        let mut count = 0;
        volume
            .list(dir, |entry| {
                let name = format!("F{group}{count:04}.BIN");
                assert_eq!(entry.name, name);
                assert_eq!(entry.alias, name);
                let Node::File(file) = entry.node else {
                    panic!()
                };
                assert_eq!(file.size, if count == 9999 { 100 + group } else { 0 });
                count += 1;
                Ok(true)
            })
            .unwrap();
        assert_eq!(count, 10_000);
    }
    assert_eq!(reads.get(), 0);
    assert_eq!(
        volume.open("/SET0/F00000.BIN"),
        Ok(File { first: 0, size: 0 })
    );
    for group in 0..10 {
        let file = volume
            .open(&format!("/SET{group}/F{group}9999.BIN"))
            .unwrap();
        let mut tail = [0xcc; 4];
        let mut reader = volume.reader(file).unwrap();
        assert_eq!(reader.read_at(98 + group, &mut tail), Ok(2));
        assert_eq!(
            tail,
            [98 + 2 * group as u8, 99 + 2 * group as u8, 0xcc, 0xcc]
        );
    }
    assert_eq!(reads.get(), 10);
}

#[test]
fn open_beneath_thirty_two_directories() {
    let reads = Cell::new(0);
    let mut volume = Volume::mount(Tree(&reads)).unwrap();
    let file = volume
        .open(&format!("{}/END.BIN", "/NEXT".repeat(32)))
        .unwrap();
    assert_eq!(file.size, 512);
    assert_eq!(reads.get(), 0);
    let mut bytes = [0; 3];
    assert_eq!(volume.reader(file).unwrap().read_at(245, &mut bytes), Ok(3));
    assert_eq!(bytes, [255, 0, 1]);
    assert_eq!(reads.get(), 1);
}

// FAT32 File System Specification 1.03, Boot Sector and BPB, FAT Data
// Structure and FAT Directory Structure. One 512-byte sector per cluster.
// Two dot entries plus 10000 files occupy 626 clusters per directory.
const DATA: u32 = 32 + 512;
const WIDTH: u32 = 626;
const DEEP: u32 = 3 + 10 * WIDTH;
const PAYLOAD: u32 = DEEP + 32;

struct Tree<'a>(&'a Cell<usize>);

fn slot(out: &mut [u8], name: &str, cluster: u32, size: Option<u32>) {
    out[..11].copy_from_slice(name.as_bytes());
    out[11] = if size.is_some() { 32 } else { 16 };
    out[26..28].copy_from_slice(&u16::try_from(cluster).unwrap().to_le_bytes());
    out[28..32].copy_from_slice(&size.unwrap_or_default().to_le_bytes());
}

fn dots(out: &mut [u8], current: u32, parent: u32) {
    slot(out, ".          ", current, None);
    slot(&mut out[32..], "..         ", parent, None);
}

impl Blocks for Tree<'_> {
    fn sectors(&self) -> u64 {
        u64::from(DATA + 65534)
    }
    fn read(&mut self, sector: u32, out: &mut [u8; 512]) -> Result<(), Error> {
        out.fill(0);
        match sector {
            0 => {
                out[11..17].copy_from_slice(&[0, 2, 1, 32, 0, 1]);
                out[21] = 0xf8;
                out[32..36].copy_from_slice(&(self.sectors() as u32).to_le_bytes());
                out[36..40].copy_from_slice(&512u32.to_le_bytes());
                out[44] = 2;
                out[510..].copy_from_slice(&[0x55, 0xaa]);
            }
            32..DATA => {
                for (i, b) in out.chunks_exact_mut(4).enumerate() {
                    let c = (sector - 32) * 128 + i as u32;
                    let link = if c == 0 {
                        0x0fff_fff8
                    } else if (3..DEEP).contains(&c) && !(c - 2).is_multiple_of(WIDTH) {
                        c + 1
                    } else if c <= PAYLOAD + 10 {
                        0x0fff_ffff
                    } else {
                        0
                    };
                    b.copy_from_slice(&link.to_le_bytes());
                }
            }
            DATA => {
                for group in 0..10 {
                    slot(
                        &mut out[32 * group..],
                        &format!("SET{group}       "),
                        3 + group as u32 * WIDTH,
                        None,
                    );
                }
                slot(&mut out[320..], "NEXT       ", DEEP, None);
            }
            n if n > DATA => {
                let c = n - DATA + 2;
                if c < DEEP {
                    let group = (c - 3) / WIDTH;
                    let page = (c - 3) % WIDTH;
                    if page == 0 {
                        dots(out, c, 0);
                    }
                    for (i, b) in out.chunks_exact_mut(32).enumerate() {
                        let index = page * 16 + i as u32;
                        if !(2..10002).contains(&index) {
                            continue;
                        }
                        let number = group * 10000 + index - 2;
                        let (head, size) = if index == 10001 {
                            (PAYLOAD + group, 100 + group)
                        } else {
                            (0, 0)
                        };
                        slot(b, &format!("F{number:05}  BIN"), head, Some(size));
                    }
                } else if c < PAYLOAD {
                    dots(out, c, if c == DEEP { 0 } else { c - 1 });
                    if c + 1 == PAYLOAD {
                        slot(&mut out[64..], "END     BIN", PAYLOAD + 10, Some(512));
                    } else {
                        slot(&mut out[64..], "NEXT       ", c + 1, None);
                    }
                } else {
                    assert!(c <= PAYLOAD + 10);
                    self.0.set(self.0.get() + 1);
                    for (i, b) in out.iter_mut().enumerate() {
                        *b = (c - PAYLOAD + i as u32) as u8;
                    }
                }
            }
            _ => panic!("unexpected sector {sector}"),
        }
        Ok(())
    }
}
