use super::*;

const START: u32 = 32 + 512;
const TOTAL: u32 = START + 65534;

struct Disk {
    boot: [u8; 512],
    fat: [u8; 512],
    fault: Option<(u32, Error)>,
    capacity: u64,
}

fn put(buf: &mut [u8], offset: usize, value: u32) {
    buf[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

fn disk() -> Disk {
    let mut boot = [0; 512];
    boot[11..17].copy_from_slice(&[0, 2, 1, 32, 0, 1]);
    put(&mut boot, 32, TOTAL);
    put(&mut boot, 36, 512);
    put(&mut boot, 44, 2);
    boot[510..].copy_from_slice(&[0x55, 0xaa]);
    let mut fat = [0; 512];
    for (idx, value) in [(2, 0xffffff8), (3, 0xf0000009), (9, 5), (5, 0xfffffff)] {
        put(&mut fat, idx * 4, value);
    }
    Disk {
        boot,
        fat,
        fault: None,
        capacity: TOTAL.into(),
    }
}

impl Blocks for Disk {
    fn sectors(&self) -> u64 {
        self.capacity
    }
    fn read(&mut self, sector: u32, out: &mut [u8; 512]) -> Result<(), Error> {
        assert!(u64::from(sector) < self.capacity);
        if let Some((bad, err)) = self.fault
            && sector == bad
        {
            return Err(err);
        }
        match sector {
            0 => *out = self.boot,
            32 => *out = self.fat,
            _ => {
                for (i, b) in out.iter_mut().enumerate() {
                    *b = sector.wrapping_add(i as u32) as u8;
                }
            }
        }
        Ok(())
    }
}

const FILE: File = File {
    first: 3,
    size: 1031,
};

#[test]
fn fragmented_binary_ranges_and_eof() {
    let mut volume = Volume::mount(disk()).unwrap();
    let mut reader = volume.reader(FILE).unwrap();
    let mut out = [0xcc; 600];
    assert_eq!(reader.read_at(509, &mut out), Ok(522));
    for (i, byte) in out[..522].iter().enumerate() {
        let pos = 509 + i;
        assert_eq!(*byte, ([545, 551, 547][pos / 512] + pos % 512) as u8);
    }
    assert_eq!(&out[522..], &[0xcc; 78]);
    assert_eq!(reader.read_at(1031, &mut out), Ok(0));
    assert_eq!(reader.read_at(u64::MAX, &mut out), Ok(0));
    assert_eq!(reader.read_at(0, &mut []), Ok(0));
    assert_eq!(reader.read_at(512, &mut out[..1]), Ok(1));
    assert_eq!(out[0], 551u32 as u8);
}

#[test]
fn geometry_rejects_bad_fields_and_truncated_or_overflowing_extents() {
    for (i, b) in [
        (510, 0),
        (511, 0),
        (11, 1),
        (12, 4),
        (13, 0),
        (13, 3),
        (13, 128),
        (14, 0),
        (16, 0),
        (16, 3),
        (17, 1),
        (19, 1),
        (22, 1),
        (40, 128),
        (42, 1),
        (44, 1),
    ] {
        let mut d = disk();
        d.boot[i] = b;
        assert_eq!(Volume::mount(d).err(), Some(Error::Geometry), "field {i}");
    }
    for (i, n) in [
        (32, START + 65524),
        (32, 1),
        (36, 511),
        (36, u32::MAX),
        (44, 65536),
        (32, START + 0x0fffffef),
    ] {
        let mut d = disk();
        d.capacity = u32::MAX.into();
        put(&mut d.boot, i, n);
        assert_eq!(Volume::mount(d).err(), Some(Error::Geometry), "{i} {n}");
    }
    for capacity in [0, u64::from(TOTAL - 1)] {
        let mut d = disk();
        d.capacity = capacity;
        assert_eq!(Volume::mount(d).err(), Some(Error::Geometry));
    }
    let mut d = disk();
    d.boot[16] = 2;
    put(&mut d.boot, 36, 1 << 31);
    assert_eq!(Volume::mount(d).err(), Some(Error::Geometry));
}

#[test]
fn geometry_boundaries_and_multiple_sectors_per_cluster() {
    for stride in [1, 2, 64] {
        let mut d = disk();
        d.boot[13] = stride;
        d.boot[16] = 2;
        let total = 32 + 1024 + 65525 * u32::from(stride);
        put(&mut d.boot, 32, total);
        put(&mut d.boot, 44, 65526);
        d.capacity = total.into();
        let mut v = Volume::mount(d).unwrap();
        assert_eq!(v.root(), 65526);
        assert!(v.valid_cluster(2));
        assert!(!v.valid_cluster(1));
        assert!(!v.valid_cluster(65527));
        let size = u32::from(stride) * 512 * 3;
        let mut r = v.reader(File { first: 3, size }).unwrap();
        let mut b = [0; 2];
        assert_eq!(r.read_at(u64::from(size / 3 - 1), &mut b), Ok(2));
        assert_eq!(
            b,
            [
                (1056 + 2 * u32::from(stride) - 2) as u8,
                (1056 + 7 * u32::from(stride)) as u8
            ]
        );
        assert_eq!(r.read_at(0, &mut b), Ok(2));
        assert_eq!(b[0], (1056 + u32::from(stride)) as u8);
    }
}

#[test]
fn empty_files_and_chain_bounds() {
    let mut v = Volume::mount(disk()).unwrap();
    let mut b = [7; 1];
    assert_eq!(
        v.reader(File { first: 0, size: 0 })
            .unwrap()
            .read_at(0, &mut b),
        Ok(0)
    );
    assert_eq!(b, [7]);
    for (first, size) in [(2, 0), (0, 1), (1, 1), (65536, 1), (3, 512), (3, 1537)] {
        assert_eq!(v.reader(File { first, size }).err(), Some(Error::Chain));
    }
    assert_eq!(
        v.reader(File {
            first: 3,
            size: 524288 * 512 + 1
        })
        .err(),
        Some(Error::Limit)
    );
    assert_eq!(
        v.reader(File {
            first: 3,
            size: 524288 * 512
        })
        .err(),
        Some(Error::Chain)
    );
}

#[test]
fn broken_chains_fail_before_any_payload() {
    for link in [0, 1, 65536, 0xffffff0, 0xffffff7, 3, 9, 5] {
        let mut d = disk();
        put(&mut d.fat, 5 * 4, link);
        let mut v = Volume::mount(d).unwrap();
        assert_eq!(v.reader(FILE).err(), Some(Error::Chain));
        assert_eq!(
            v.visit_chain(3, |_| panic!("bad chain exposed")),
            Err(Error::Chain)
        );
    }
}

#[test]
fn sector_visits_stop_and_propagate_failure() {
    let mut v = Volume::mount(disk()).unwrap();
    let mut seen = 0;
    v.visit_chain(3, |b| {
        assert_eq!(b[0], [33, 39, 35][seen]);
        seen += 1;
        Ok(true)
    })
    .unwrap();
    assert_eq!(seen, 3);
    v.visit_chain(3, |_| {
        seen += 1;
        Ok(false)
    })
    .unwrap();
    assert_eq!(seen, 4);
    assert_eq!(
        v.visit_chain(2, |_| Err(Error::Cancelled)),
        Err(Error::Cancelled)
    );
}

#[test]
fn errors_at_mount_validation_and_after_partial_progress() {
    let mut d = disk();
    d.fault = Some((0, Error::Io));
    assert_eq!(Volume::mount(d).err(), Some(Error::Io));
    let mut d = disk();
    d.fault = Some((32, Error::Cancelled));
    let mut v = Volume::mount(d).unwrap();
    assert_eq!(v.reader(FILE).err(), Some(Error::Cancelled));
    let mut d = disk();
    d.fault = Some((551, Error::Io));
    let mut v = Volume::mount(d).unwrap();
    let mut b = [0; 2];
    let mut r = v.reader(FILE).unwrap();
    assert_eq!(r.read_at(511, &mut b), Err(Error::Io));
    assert_eq!(b, [32, 0]);
    assert_eq!(r.read_at(0, &mut b), Ok(2));
    assert_eq!(b, [33, 34]);
    assert_eq!(v.visit_chain(3, |_| Ok(true)), Err(Error::Io));
}

// Keep the other fields valid even when a broken parser uses the wrong
// reserved-sector or copy count to compute the start of the data region.
#[test]
fn each_extent_field_is_checked_independently() {
    for (reserved, copies) in [(0, 1), (32, 0), (32, 3), (1, 1)] {
        let mut d = disk();
        d.boot[14] = reserved;
        d.boot[16] = copies;
        let sectors = u32::from(reserved) + 512 * u32::from(copies) + 65534;
        put(&mut d.boot, 32, sectors);
        d.capacity = sectors.into();
        assert_eq!(Volume::mount(d).is_ok(), reserved == 1);
    }
    for i in [18, 20, 23, 41, 43, 47] {
        let mut d = disk();
        d.boot[i] = 1;
        assert_eq!(Volume::mount(d).err(), Some(Error::Geometry));
    }
}

struct Large {
    fat_reads: u32,
    payload_reads: u32,
}

// A 256 MiB file in descending clusters, at the far end of a sparse volume.
// Synthesize one FAT sector at a time, without a backing allocation.
const LARGE_FIRST: u32 = 65535;
const LARGE_COUNT: u32 = 8192;
const LARGE_SIZE: u32 = 256 * 1024 * 1024;
impl Blocks for Large {
    fn sectors(&self) -> u64 {
        u64::from(START + 65534 * 64)
    }
    fn read(&mut self, sector: u32, out: &mut [u8; 512]) -> Result<(), Error> {
        assert!(u64::from(sector) < self.sectors());
        match sector {
            0 => {
                *out = disk().boot;
                out[13] = 64;
                put(out, 32, self.sectors() as u32);
            }
            32..START => {
                self.fat_reads += 1;
                for i in 0..128 {
                    let cluster = (sector - 32) * 128 + i;
                    let value = match cluster {
                        2 => 0xffffff8,
                        n if n == LARGE_FIRST + 1 - LARGE_COUNT => 0xffffff8,
                        n if n > LARGE_FIRST + 1 - LARGE_COUNT => n - 1,
                        _ => 0,
                    };
                    put(out, i as usize * 4, value);
                }
            }
            START.. => {
                self.payload_reads += 1;
                let relative = sector - START;
                let index = LARGE_FIRST - (relative / 64 + 2);
                let logical = index * 64 + relative % 64;
                for chunk in out.chunks_exact_mut(4) {
                    chunk.copy_from_slice(&logical.to_le_bytes());
                }
            }
            _ => panic!("unexpected sector"),
        }
        Ok(())
    }
}

#[test]
fn large_file_crosses_fat_sectors_and_reuses_forward_progress() {
    let mut v = Volume::mount(Large {
        fat_reads: 0,
        payload_reads: 0,
    })
    .unwrap();
    let mut reader = v
        .reader(File {
            first: LARGE_FIRST,
            size: LARGE_SIZE,
        })
        .unwrap();
    let mut buf = [0; 4096];
    for offset in [0, 110_123_455, 110_127_551, LARGE_SIZE - 4096] {
        assert_eq!(reader.read_at(offset.into(), &mut buf), Ok(4096));
        for (i, b) in buf.iter().enumerate() {
            let pos = offset + i as u32;
            assert_eq!(*b, (pos / 512).to_le_bytes()[(pos % 4) as usize]);
        }
    }
    assert_eq!(v.blocks.fat_reads, 2 * LARGE_COUNT - 1);
    assert_eq!(v.blocks.payload_reads, 34);
}

#[test]
fn maximum_cluster_and_last_fat_word_boundaries() {
    for (clusters, fat, valid) in [
        (65534, 512, true),
        (65535, 512, false),
        (65535, 513, true),
        (0x0fffffee, 2097152, true),
        (0x0fffffef, 2097152, false),
    ] {
        let mut d = disk();
        let sectors = 32 + fat + clusters;
        put(&mut d.boot, 32, sectors);
        put(&mut d.boot, 36, fat);
        put(&mut d.boot, 44, clusters + 1);
        d.capacity = sectors.into();
        assert_eq!(Volume::mount(d).is_ok(), valid, "{clusters} clusters");
    }
}

#[test]
fn invalid_start_never_fetches_a_link() {
    let mut d = disk();
    d.fault = Some((32, Error::Io));
    let mut v = Volume::mount(d).unwrap();
    assert_eq!(
        v.reader(File { first: 1, size: 1 }).err(),
        Some(Error::Chain)
    );
    assert_eq!(v.visit_chain(0, |_| Ok(true)), Err(Error::Chain));
}

#[test]
fn visits_all_sectors_of_each_cluster_in_order() {
    let mut d = disk();
    d.boot[13] = 2;
    put(&mut d.boot, 32, START + 2 * 65534);
    d.capacity = u64::from(START + 2 * 65534);
    let mut v = Volume::mount(d).unwrap();
    let mut seen = 0;
    v.visit_chain(3, |sector| {
        assert_eq!(sector[0], [34, 35, 46, 47, 38, 39][seen]);
        seen += 1;
        Ok(true)
    })
    .unwrap();
    assert_eq!(seen, 6);
}
