//! A fixed FAT12 volume on the host's synthetic data partition. Field
//! offsets and 12-bit packing follow the Microsoft FAT specification,
//! version 1.03, Boot Sector, FAT Data Structure and Directory Structure.

use crate::{Result, SCENARIO_DISKS, Scenario, gpt_image, line_starting, pci_scenarios};

/// One root sector after the reserved sector and two three-sector FATs.
/// The two files use odd clusters, hence the high twelve bits at 3n/2.
/// The kernel under test shares neither the writer nor its expected text.
fn image(file: Option<(usize, u16, &[u8])>) -> Vec<u8> {
    let mut disk = gpt_image::image();
    let volume = &mut disk[576 * 512..1536 * 512];
    let boot = &mut volume[..512];
    boot[..11].copy_from_slice(b"\xeb\x3c\x90BISMUTH ");
    boot[11..13].copy_from_slice(&512u16.to_le_bytes());
    boot[13] = 1; // sectors per cluster
    boot[14..16].copy_from_slice(&1u16.to_le_bytes()); // reserved
    boot[16] = 2; // FATs
    boot[17..19].copy_from_slice(&16u16.to_le_bytes()); // root entries
    boot[19..21].copy_from_slice(&960u16.to_le_bytes());
    boot[21] = 0xf8;
    boot[22..24].copy_from_slice(&3u16.to_le_bytes());
    boot[24..26].copy_from_slice(&32u16.to_le_bytes()); // sectors per track
    boot[26..28].copy_from_slice(&64u16.to_le_bytes()); // heads
    boot[28..32].copy_from_slice(&576u32.to_le_bytes()); // hidden sectors
    boot[36] = 0x80;
    boot[38] = 0x29;
    boot[39..43].copy_from_slice(&0xb15a_0272u32.to_le_bytes());
    boot[43..62].copy_from_slice(b"NO NAME    FAT12   ");
    boot[510..].copy_from_slice(&[0x55, 0xaa]);

    for sector in [1, 4] {
        let fat = &mut volume[sector * 512..(sector + 3) * 512];
        fat[..3].copy_from_slice(&[0xf8, 0xff, 0xff]);
        if let Some((_, cluster, _)) = file {
            let at = 3 * usize::from(cluster) / 2;
            fat[at..at + 2].copy_from_slice(&[0xf0, 0xff]);
        }
    }
    if let Some((slot, cluster, text)) = file {
        let root = &mut volume[7 * 512..8 * 512];
        for deleted in root[..slot * 32].chunks_exact_mut(32) {
            deleted[0] = 0xe5;
        }
        let entry = &mut root[slot * 32..][..32];
        entry[..11].copy_from_slice(b"HELLO   TXT");
        entry[11] = 0x20;
        entry[26..28].copy_from_slice(&cluster.to_le_bytes());
        entry[28..32].copy_from_slice(&(text.len() as u32).to_le_bytes());
        let at = (8 + usize::from(cluster) - 2) * 512;
        volume[at..at + text.len()].copy_from_slice(text);
    }
    disk
}

/// A second file beyond a deleted slot and stale bytes beyond the end.
fn ordinary() -> Vec<u8> {
    let mut disk = image(Some((0, 5, b"Hello from Bismuth!")));
    for fat in [577 * 512, 580 * 512] {
        // Cluster 19, the upper 12 bits of the pair at byte 28.
        disk[fat + 28..fat + 30].copy_from_slice(&[0xf0, 0xff]);
    }
    let root = &mut disk[583 * 512..584 * 512];
    root[32] = 0xe5;
    let extra = &mut root[64..96];
    extra[..11].copy_from_slice(b"EXTRA   BIN");
    extra[11] = 0x20;
    extra[26..28].copy_from_slice(&19u16.to_le_bytes());
    extra[28..32].copy_from_slice(&7u32.to_le_bytes());
    // Slot 3 stays zero. Slot 4 would look like another file if scanned.
    root.copy_within(64..96, 128);
    root[128..139].copy_from_slice(b"STALE   TXT");
    disk[601 * 512..601 * 512 + 7].copy_from_slice(b"Example");
    disk
}

/// HELLO.TXT spans clusters 5 and 19. A consecutive read would return
/// printable but incorrect text. Bytes past the declared end are invalid.
fn chain() -> Vec<u8> {
    let mut disk = image(Some((0, 5, &[b'A'; 512])));
    let root = 583 * 512;
    disk[root + 28..root + 32].copy_from_slice(&520u32.to_le_bytes());
    for fat in [577 * 512, 580 * 512] {
        // Both entries are odd and occupy the high twelve bits.
        disk[fat + 7..fat + 9].copy_from_slice(&(19u16 << 4).to_le_bytes());
        disk[fat + 28..fat + 30].copy_from_slice(&[0xf0, 0xff]);
    }
    disk[588 * 512 - 8..588 * 512].copy_from_slice(b"Bismuth ");
    disk[588 * 512..588 * 512 + 8].copy_from_slice(b"not here");
    let last = &mut disk[601 * 512..602 * 512];
    last[..8].copy_from_slice(b"on disk!");
    last[8..].fill(0xff);
    disk
}

/// Keep the file and both entry arrays intact. Only the low bit of one
/// header's CRC-32 field (UEFI 2.10, table 5.5) differs from nvme-file.
fn damaged_header(lba: u64) -> Vec<u8> {
    let mut disk = ordinary();
    disk[(lba * gpt_image::BLOCK_BYTES) as usize + 16] ^= 1;
    disk
}

pub fn scenarios(kernel: &[u8]) -> Result<[Scenario; 7]> {
    let two = &["HELLO.TXT bytes=19", "EXTRA.BIN bytes=7"];
    let case = |name: &'static str,
                contents: fn() -> Vec<u8>,
                directory: Option<&[&str]>,
                line: &str,
                reads: u8|
     -> Result<Scenario> {
        let mut run = pci_scenarios(kernel)?.remove(0);
        run.name = name;
        let path = format!("{SCENARIO_DISKS}/{name}.img");
        let left = line_starting(&run, "BISMUTH KERNEL NVME LEFT ")?;
        let drive = run
            .devices
            .chunks_exact_mut(2)
            .find(|pair| pair[1].starts_with("if=none,id=nv0,"))
            .ok_or("missing NVMe drive for file test")?;
        if name == "nvme-file-error" {
            // Firmware also reads across sector 587. Keep the rule active for
            // the kernel's single-sector read. The path is fixed ASCII.
            drive[0] = "-blockdev".into();
            drive[1] = format!(
                r#"{{"driver":"blkdebug","node-name":"nv0","read-only":true,"image":{{"driver":"file","filename":"{path}","read-only":true}},"inject-error":[{{"event":"none","iotype":"read","sector":587,"once":false}}]}}"#
            );
            run.lines[left] = format!(
                "BISMUTH KERNEL NVME LEFT 0000:00:05.0 reads={reads} kept=6; \
                reset again in [reset:1..=7500000]us, bus mastering turned off: command=0x403"
            );
            run.lines.insert(
                left + 1,
                "BISMUTH KERNEL NVME RESET 0000:00:05.0 was-enabled=1 was-ready=1 \
                 wrote=1 enabled=0 ready=0 fatal=0 waited=[=reset]us \
                 was-master=1 master=0 command=0x403"
                    .into(),
            );
        } else {
            drive[1] = format!("if=none,id=nv0,format=raw,readonly=on,file={path}");
            run.lines[left] = run.lines[left].replace("reads=11 ", &format!("reads={reads} "));
        }
        run.image = Some(path);
        run.contents = Some(contents);
        run.lines
            .insert(left, format!("BISMUTH KERNEL FILE {line}"));
        if let Some(entries) = directory {
            let mut listing = entries
                .iter()
                .map(|entry| format!("BISMUTH KERNEL DIR {entry}"))
                .collect::<Vec<_>>();
            listing.push(format!(
                "BISMUTH KERNEL DIR partition=1 files={}",
                entries.len()
            ));
            run.lines.splice(left..left, listing);
        }
        run.absent_prefixes = if line.starts_with("ERROR:") {
            &["BISMUTH KERNEL FILE partition="]
        } else {
            &["BISMUTH KERNEL FILE ERROR:"]
        };
        Ok(run)
    };
    // One valid header still lets the GPT reader list the partitions.
    // Stop there, after block zero, two headers and one array (four reads).
    let refused = |name, contents, copy: &str, health: &str| -> Result<Scenario> {
        let mut run = case(name, contents, None, "ERROR: unsupported test volume", 7)?;
        let table = line_starting(&run, "BISMUTH KERNEL GPT ")?;
        run.lines[table] = format!(
            "BISMUTH KERNEL GPT 0000:00:05.0 copy={copy} mbr=protective disk={} entries={} used={} {health}",
            gpt_image::DISK.text(),
            gpt_image::ENTRIES,
            gpt_image::PARTITIONS.len()
        );
        Ok(run)
    };
    Ok([
        case(
            "nvme-file",
            ordinary,
            Some(two),
            "partition=1 name=HELLO.TXT bytes=19 text=\"Hello from Bismuth!\"",
            16,
        )?,
        case(
            "nvme-file-moved",
            || image(Some((3, 19, b"Moved on disk!"))),
            Some(&["HELLO.TXT bytes=14"]),
            "partition=1 name=HELLO.TXT bytes=14 text=\"Moved on disk!\"",
            16,
        )?,
        case(
            "nvme-file-missing",
            || image(None),
            Some(&[]),
            "ERROR: HELLO.TXT not found",
            13,
        )?,
        case(
            "nvme-file-error",
            ordinary,
            Some(two),
            "ERROR: test disk read failed",
            15,
        )?,
        refused(
            "nvme-file-bad-primary",
            || damaged_header(1),
            "backup",
            "primary=header-checksum backup=ok",
        )?,
        refused(
            "nvme-file-bad-backup",
            || damaged_header(gpt_image::BLOCKS - 1),
            "primary",
            "primary=ok backup=header-checksum",
        )?,
        case(
            "nvme-file-chain",
            chain,
            Some(&["HELLO.TXT bytes=520"]),
            "partition=1 name=HELLO.TXT bytes=520 fnv1a=0xb2c5e95ad97d56f8",
            19,
        )?,
    ])
}
pub const CONSOLE: &str = "nvme-file-console";
pub const READY: &str = "BISMUTH KERNEL CONSOLE ready";
pub const COMMANDS: [&[u8]; 7] = [
    b"ls\n",
    b"cat ../BAD\n",
    b"cat EXTRA.BIN\n",
    b"cat STALE.TXT\n",
    b"cat HELLO.TXT\n",
    b"cat LONG.TXT\n",
    b"exit\n",
];

/// Add a third file only to the console disk. Keep a deleted entry
/// between the short files and a stale entry beyond the end marker.
fn console_disk() -> Vec<u8> {
    let mut disk = ordinary();
    let root = &mut disk[583 * 512..584 * 512];
    root.copy_within(96..160, 128);
    let long = &mut root[96..128];
    long[..11].copy_from_slice(b"LONG    TXT");
    long[11] = 0x20;
    long[26..28].copy_from_slice(&7u16.to_le_bytes());
    long[28..32].copy_from_slice(&520u32.to_le_bytes());
    for fat in [577 * 512, 580 * 512] {
        // Clusters 7 and 21 occupy the upper twelve bits of their pairs.
        disk[fat + 10..fat + 12].copy_from_slice(&(21u16 << 4).to_le_bytes());
        disk[fat + 31..fat + 33].copy_from_slice(&[0xf0, 0xff]);
    }
    let first = &mut disk[589 * 512..590 * 512];
    first[..52].copy_from_slice(b"BISMUTH KERNEL CONSOLE ready !!!! X64 Exception Type");
    first[52..504].fill(b'.');
    first[504..].copy_from_slice(b"Bismuth ");
    disk[590 * 512..590 * 512 + 8].copy_from_slice(b"not here");
    let last = &mut disk[603 * 512..604 * 512];
    last[..8].copy_from_slice(b"on disk!");
    last[8..].fill(0xff);
    disk
}

/// Each operation starts at a prompt and reads the volume header and root for itself.
pub fn console(kernel: &[u8]) -> Result<Scenario> {
    let [mut run, ..] = scenarios(kernel)?;
    run.name = CONSOLE;
    run.contents = Some(console_disk);
    // The exact console dialogue includes one missing file. It also
    // rejects every extra FILE ERROR, which ordinary boots forbid outright.
    run.absent_prefixes = &[];
    let path = format!("{SCENARIO_DISKS}/{CONSOLE}.img");
    let drive = run
        .devices
        .iter_mut()
        .find(|arg| arg.starts_with("if=none,id=nv0,"))
        .ok_or("missing console drive")?;
    *drive = format!("if=none,id=nv0,format=raw,readonly=on,file={path}");
    run.image = Some(path);
    let left = line_starting(&run, "BISMUTH KERNEL NVME LEFT ")?;
    run.lines[left] = run.lines[left].replace("reads=16 ", "reads=33 ");
    let dots = ".".repeat(452);
    run.lines.splice(left..left, [
        READY.into(),
        "BISMUTH KERNEL FILE partition=1 name=LONG.TXT bytes=520 fnv1a=0xc40e39ef8d53762".into(),
        format!(r#"BISMUTH KERNEL FILE DATA text="BISMUTH KERNEL CONSOLE ready !!!! X64 Exception Type{dots}Bismuth on disk!""#),
        READY.into(),
        "BISMUTH KERNEL CONSOLE exit".into(),
    ]);
    let file = line_starting(&run, "BISMUTH KERNEL FILE partition=")?;
    run.lines.splice(
        file..file,
        [
            READY.into(),
            "BISMUTH KERNEL CONSOLE rejected".into(),
            READY.into(),
            r#"BISMUTH KERNEL FILE partition=1 name=EXTRA.BIN bytes=7 text="Example""#.into(),
            READY.into(),
            "BISMUTH KERNEL FILE ERROR: STALE.TXT not found".into(),
            READY.into(),
        ],
    );
    let listing = line_starting(&run, "BISMUTH KERNEL DIR ")?;
    run.lines.insert(listing, READY.into());
    let count = line_starting(&run, "BISMUTH KERNEL DIR partition=")?;
    run.lines[count] = "BISMUTH KERNEL DIR partition=1 files=3".into();
    run.lines
        .insert(count, "BISMUTH KERNEL DIR LONG.TXT bytes=520".into());
    Ok(run)
}

/// Count only complete prompt lines. The same bytes can be polled many
/// times, and a prompt can arrive in several reads.
pub fn prompted(bytes: &[u8], sent: usize) -> bool {
    bytes
        .split_inclusive(|&byte| byte == b'\n')
        .filter(|line| {
            line.strip_suffix(b"\n")
                .is_some_and(|line| line.strip_suffix(b"\r").unwrap_or(line) == READY.as_bytes())
        })
        .count()
        == sent + 1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_image_directory_has_two_files_and_a_stale_entry_after_the_end() {
        let disk = ordinary();
        let root = &disk[583 * 512..584 * 512];
        assert_eq!(&root[..12], b"HELLO   TXT\x20");
        assert_eq!(&root[26..32], &[5, 0, 19, 0, 0, 0]);
        assert_eq!(root[32], 0xe5);
        assert_eq!(&root[64..76], b"EXTRA   BIN\x20");
        assert_eq!(&root[84..86], &[0, 0]);
        assert_eq!(&root[90..96], &[19, 0, 7, 0, 0, 0]);
        assert_eq!(root[96], 0);
        assert_eq!(&root[128..140], b"STALE   TXT\x20");
        for fat in [577 * 512, 580 * 512] {
            assert_eq!(&disk[fat + 28..fat + 30], &[0xf0, 0xff]);
        }
        assert_eq!(&disk[601 * 512..601 * 512 + 7], b"Example");
    }

    #[test]
    fn file_image_layout_is_pinned_at_absolute_disk_offsets() {
        let plain = crate::gpt_image::image();
        for (slot, cluster, message, sector, packed) in [
            (0, 5, &b"Hello from Bismuth!"[..], 587, 7),
            (3, 19, &b"Moved on disk!"[..], 601, 28),
        ] {
            let disk = image(Some((slot, cluster, message)));
            assert_eq!(&disk[..576 * 512], &plain[..576 * 512]);
            assert_eq!(&disk[1536 * 512..], &plain[1536 * 512..]);
            let start = 576 * 512;
            assert_eq!(
                &disk[start + 11..start + 36],
                &[
                    0, 2, 1, 1, 0, 2, 16, 0, 192, 3, 248, 3, 0, 32, 0, 64, 0, 64, 2, 0, 0, 0, 0, 0,
                    0
                ]
            );
            assert_eq!(&disk[start + 510..start + 512], &[0x55, 0xaa]);
            for fat in [577 * 512, 580 * 512] {
                assert_eq!(&disk[fat..fat + 3], &[0xf8, 0xff, 0xff]);
                assert_eq!(&disk[fat + packed..fat + packed + 2], &[0xf0, 0xff]);
            }
            let root = &disk[583 * 512..584 * 512];
            for earlier in root[..slot * 32].chunks_exact(32) {
                assert_eq!(earlier[0], 0xe5);
            }
            let entry = &root[slot * 32..];
            assert_eq!(&entry[..12], b"HELLO   TXT\x20");
            assert_eq!(&entry[20..22], &[0, 0]);
            assert_eq!(&entry[26..28], &cluster.to_le_bytes());
            assert_eq!(&entry[28..32], &(message.len() as u32).to_le_bytes());
            assert_eq!(entry[32], 0);
            assert_eq!(&disk[sector * 512..sector * 512 + message.len()], message);
        }
        let missing = image(None);
        assert_eq!(missing[583 * 512], 0);
        assert_eq!(
            &missing[576 * 512..577 * 512],
            &image(Some((0, 5, b"Hello from Bismuth!")))[576 * 512..577 * 512]
        );
    }
}
