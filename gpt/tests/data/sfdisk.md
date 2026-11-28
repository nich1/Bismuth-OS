# The tables in `sfdisk-512.bin` and `sfdisk-4096.bin`

Two GUID Partition Tables made by util-linux `sfdisk`, not by this
library, each on a 1 MiB disk image: one with 512-byte blocks (2048 of
them) and one with 4096-byte blocks (256). The tests
`reads_a_table_sfdisk_made_on_512_byte_blocks` and
`reads_a_table_sfdisk_made_on_4096_byte_blocks` in `gpt/src/tests.rs`
rebuild the images and read them.

## What the files hold

Each file is the image's non-zero bytes as records, one after another: a
64-bit byte offset into the image, a 32-bit length and that many bytes, all
little-endian. Every byte not in a record is zero. A run of zeros shorter
than 16 bytes stays inside its record.

| File | Records | Image SHA-256 |
|---|---|---|
| `sfdisk-512.bin` | 9, see below | `6fc85b52b8a01865c82a7754ea45dbf08989768e72f94c6e1f90161e183a2c13` |
| `sfdisk-4096.bin` | 8, see below | `b8f50d161f680fa1c348c7758a56c493c6365cf3f4258eeb40c627d27d901f0f` |

The records of `sfdisk-512.bin`, by byte offset into the image:

- 1: 448, 12 bytes, the non-zero part of the protective record, which
  starts at 446.
- 2: 510, 94 bytes, the MBR's marker (510 and 511) and the primary header
  (512 to 603, block 1's first 92 bytes): one record because they touch.
- 3 to 5: 1024, 1152 and 1280, the non-zero start of each of the three
  entries in block 2.
- 6 to 8: 1031680, 1031808 and 1031936, the same three entries of the
  backup's array, in block 2015.
- 9: 1048064, 92 bytes, the backup header, block 2047.

The records of `sfdisk-4096.bin`: 448, 11 bytes, the protective record;
510, 2 bytes, the marker; 4096, 92 bytes, the primary header (block 1,
not touching the marker); 8192 and 8320, the two entries in block 2;
1028096 and 1028224, the backup's two entries in block 251; 1044480, 92
bytes, the backup header, block 255.

What `sfdisk --dump` printed for each:

```text
label: gpt
label-id: 5B1D3E7A-9C2F-4E61-8A0B-1C2D3E4F5061
first-lba: 34
last-lba: 2014
sector-size: 512
d512.img1 : start=34, size=256, type=C12A7328-F81F-11D2-BA4B-00A0C93EC93B, uuid=0A1B2C3D-4E5F-4071-8293-A4B5C6D7E8F9, name="EFI system", attrs="RequiredPartition"
d512.img2 : start=290, size=1024, type=0FC63DAF-8483-4772-8E79-3D69D8477DE4, uuid=F0E1D2C3-B4A5-4697-8879-6A5B4C3D2E1F, name="Bismuth data", attrs="LegacyBIOSBootable GUID:60"
d512.img3 : start=1400, size=600, type=EBD0A0A2-B9E5-4433-87C0-68B6B72699C7, uuid=11223344-5566-4778-899A-ABBCCDDEEFF0, name="Ünïcode ✓"

label: gpt
label-id: 6C2E4F8B-AD30-4F72-9B1C-2D3E4F506172
first-lba: 6
last-lba: 250
sector-size: 4096
d4096.img1 : start=6, size=64, type=C12A7328-F81F-11D2-BA4B-00A0C93EC93B, uuid=1B2C3D4E-5F60-4182-93A4-B5C6D7E8F90A, name="EFI system"
d4096.img2 : start=70, size=150, type=0FC63DAF-8483-4772-8E79-3D69D8477DE4, uuid=E1D2C3B4-A596-4788-796A-5B4C3D2E1F00, name="Bismuth data", attrs="GUID:48,63"
```

(Spacing trimmed, and the `device`, `unit` and `grain` lines left out.)

## How they were made

On the Windows development machine, without administrator rights and
without installing anything: the `docker-desktop` WSL distribution that
Docker Desktop had already put on the machine ships util-linux `sfdisk`
(`sfdisk --version`: `sfdisk from util-linux 2.41.4`), which writes a table
into a plain file. Inside it:

```sh
truncate -s 1M d512.img
sfdisk --no-reread --no-tell-kernel d512.img < layout512.txt
truncate -s 1M d4096.img
sfdisk --no-reread --no-tell-kernel --sector-size 4096 d4096.img < layout4096.txt
```

with these inputs:

```text
label: gpt
label-id: 5B1D3E7A-9C2F-4E61-8A0B-1C2D3E4F5061
first-lba: 34
start=34, size=256, type=C12A7328-F81F-11D2-BA4B-00A0C93EC93B, uuid=0A1B2C3D-4E5F-4071-8293-A4B5C6D7E8F9, name="EFI system", attrs="RequiredPartition"
start=290, size=1024, type=0FC63DAF-8483-4772-8E79-3D69D8477DE4, uuid=F0E1D2C3-B4A5-4697-8879-6A5B4C3D2E1F, name="Bismuth data", attrs="LegacyBIOSBootable,GUID:60"
start=1400, size=600, type=EBD0A0A2-B9E5-4433-87C0-68B6B72699C7, uuid=11223344-5566-4778-899A-ABBCCDDEEFF0, name="Ünïcode ✓"
```

```text
label: gpt
label-id: 6C2E4F8B-AD30-4F72-9B1C-2D3E4F506172
first-lba: 6
start=6, size=64, type=C12A7328-F81F-11D2-BA4B-00A0C93EC93B, uuid=1B2C3D4E-5F60-4182-93A4-B5C6D7E8F90A, name="EFI system"
start=70, size=150, type=0FC63DAF-8483-4772-8E79-3D69D8477DE4, uuid=E1D2C3B4-A596-4788-796A-5B4C3D2E1F00, name="Bismuth data", attrs="GUID:48,GUID:63"
```

The identifiers were chosen by hand so the tests can name them, and the
third name has characters outside ASCII. A throwaway Python script then
wrote each image's non-zero bytes as the records above, and checked that
rebuilding the image from them gave the same bytes. No Bismuth code was
involved in making them.
