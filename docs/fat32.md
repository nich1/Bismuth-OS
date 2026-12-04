# Reading generated FAT32 volumes

The fat32 library runs on the host without an allocator. It has no driver or
kernel attachment. Use a generated, immutable volume. Parsing external media
will require isolation. This library neither writes sectors nor repairs them.

## What a caller supplies

Implement `Blocks` for a volume starting at its own boot sector. Report its
length in 512-byte sectors and fill one entire sector on each successful read.
The bytes must stay the same for the lifetime of the mount. The source can
return `Error::Cancelled` at a sector request. There is no time limit on the
source itself.

`Volume::mount` takes ownership of the source. It checks FAT32 version zero,
the boot signature, the data and allocation table extents, and the root cluster
number. Clusters hold 1, 2, 4, 8, 16, 32 or 64 sectors. The volume must have
at least 65,525 clusters. One or two FATs with zero extended flags are
accepted. Only the first is read. A disagreeing second copy goes undetected.

## Looking up a file

Start with `volume.root()` and pass its cluster to `volume.list`. Each call
to the visitor lends a name, a short alias and metadata. Copy names you want
to keep. Returning false stops the listing. Discard partial listings on error.
Listing reads directory data and allocation links, without following file
chains. It skips deleted entries, volume labels and dot directories.

`lookup` accepts an absolute UTF-8 path. A single slash denotes the root.
Use at most 64 nonempty components of at most 255 UTF-16 units each. Matching
is exact, without case folding or normalization. The reader accepts uppercase
ASCII short aliases without lowercase flags. A long name must have a valid
slot sequence, checksum, padding and UTF-16 encoding. Lookup refuses
ambiguous matches and a directory that returns to an ancestor by its starting
cluster. It does not check whether distinct chains share storage.

## Reading bytes

`volume.open(path)` returns a regular file's first cluster and logical size.
Keep that metadata with its original volume. It grants no permissions.
`volume.reader(file)` checks the entire chain against the size before any
payload read and borrows the volume until the reader is dropped. An empty
file has first cluster zero. Each chain is limited to 524,288 clusters.

`reader.read_at(offset, buffer)` returns the number of bytes copied. A short
read ends at EOF. At or beyond EOF, or with an empty buffer, it returns zero.
Only the returned prefix contains file bytes. On error, discard the buffer
because a prefix may already have changed. Forward reads reuse the last
cluster. Seeking to an earlier cluster walks from the start again.

## What the tests measure

Run `cargo test -p bismuth-fat32`. Generated sectors exercise ten directories
of 10,000 files each, a 32-directory path and selected ranges of a separate
256 MiB file whose clusters run backwards. The large tree contains mostly
empty files. These tests count sector requests and compare bytes. They do
not measure guest latency, sustained transfer rates or physical disk use.
