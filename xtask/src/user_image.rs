//! A controlled image in simulated physical memory. No page is activated.
use bismuth_elf::place::user::plan;
use bismuth_paging::{Permissions, PhysicalMemory, map_user_page, translate_access};

#[derive(Default)]
struct Tables(Vec<[u64; 512]>);

impl PhysicalMemory for Tables {
    fn allocate_frame(&mut self) -> Option<u64> {
        let frame = self.0.len() as u64 * 4096;
        self.0.push([u64::MAX; 512]);
        Some(frame)
    }

    fn table(&mut self, address: u64) -> &mut [u64; 512] {
        &mut self.0[(address / 4096) as usize]
    }
}

#[test]
fn static_user_image_round_trip() {
    // gABI chapters 4 and 5, ELF64 file and program headers. Two unaligned
    // segments: RX followed by RW with zero fill across a page boundary.
    let mut file = [0u8; 512];
    file[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
    file[16] = 2;
    file[18] = 62;
    file[20] = 1;
    file[24..32].copy_from_slice(&0x401100u64.to_le_bytes());
    file[32] = 64;
    file[52] = 64;
    file[54] = 56;
    file[56] = 2;
    for (at, flags, offset, address, size) in [
        (64, 5, 256u64, 0x401100u64, 4u64),
        (120, 6, 320, 0x402140, 4096),
    ] {
        file[at] = 1;
        file[at + 4] = flags;
        file[at + 8..at + 16].copy_from_slice(&offset.to_le_bytes());
        file[at + 16..at + 24].copy_from_slice(&address.to_le_bytes());
        file[at + 32] = 4;
        file[at + 40..at + 48].copy_from_slice(&size.to_le_bytes());
        file[at + 48..at + 56].copy_from_slice(&4096u64.to_le_bytes());
    }
    file[256..260].copy_from_slice(b"code");
    file[320..324].copy_from_slice(b"data");
    let image = plan(&file, 0x401000..0x404000, 512, 3).unwrap();
    let mut tables = Tables(vec![[0; 512]]);
    let mut ram = [0xa5u8; 3 * 4096];
    let mut next = 0;
    let base = 0x100000;
    for s in image.placement.segments() {
        let len = s.pages as usize * 4096;
        ram[next..next + len].fill(0);
        let start = next + s.start as usize;
        let offset = s.offset as usize;
        let bytes = s.file_size as usize;
        ram[start..start + bytes].copy_from_slice(&file[offset..offset + bytes]);
        for p in 0..s.pages {
            map_user_page(
                &mut tables,
                0,
                s.page + 4096 * p,
                base + next as u64 + 4096 * p,
                Permissions {
                    write: s.flags.write,
                    execute: s.flags.execute,
                },
            )
            .unwrap();
        }
        next += len;
    }
    assert_eq!(image.entry, 0x401100);
    for i in 0..ram.len() {
        let (physical, permissions, user) =
            translate_access(&mut tables, 0, 0x401000 + i as u64).unwrap();
        assert_eq!(physical, base + i as u64);
        assert!(user);
        assert_eq!(
            permissions,
            Permissions {
                write: i >= 4096,
                execute: i < 4096
            }
        );
        let byte = match i {
            256..260 => b"code"[i - 256],
            4416..4420 => b"data"[i - 4416],
            _ => 0,
        };
        assert_eq!(ram[(physical - base) as usize], byte);
    }
    for guard in [0x400fff, 0x404000] {
        assert_eq!(translate_access(&mut tables, 0, guard), None);
    }
}
