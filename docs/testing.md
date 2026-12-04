# How Bismuth is tested

The aim is that a mistake is caught by a machine before a person has to
notice it. Every kind of test is a `cargo xtask` command, so a developer, an
agent and the pull request checks all run exactly the same thing.

## The layers

| Layer | What it catches | When it runs | Status |
|---|---|---|---|
| Compiler and lints | Type errors, undocumented unsafe code | Every build | In place |
| Unit tests on the development machine | Logic bugs in code that needs no hardware | Every pull request | In place for `xtask`, every library, and the parts of the boot stage and the kernel that need no hardware |
| Boot scenarios in QEMU | The system not working end to end | Every pull request | The scenarios below, three of which compare a picture of the screen |
| Before-and-after snapshots | Growth nobody explained | Every pull request | Two snapshots, the footprint and the stack figures; the rest planned |
| Mutation testing | Tests that still pass when the code is broken | On changed code, by the implementer and the verifier; nightly planned | `cargo xtask mutate`, below; not a step of `check` |
| Miri | Undefined behaviour in unsafe code | Every pull request | Planned, with the first unsafe data structure |
| Fuzzing | Crashes on hostile input | Nightly | Planned. The ELF reader, the hand-off reader, the ACPI reader and the GPT reader each have a fixed-seed corruption test among their unit tests |
| Proofs | Core rules holding for every possible input | Every pull request that touches the core | Planned, with the memory manager |
| Benchmarks with thresholds | Slowdowns | Every pull request | Planned, once there is something to measure |
| A run on real hardware | Whatever QEMU hides | At milestones | Planned |

Nightly jobs run on the code host's own machines. Agents only look at what
fails.

## Feature-map inline spans

The map tests in `xtask/src/main.rs` check equal-length maximal backtick
runs (including double, triple and longer delimiters), unequal runs inside
spans, unmatched runs and recovery to later spans, adjacent spans, Unicode
and empty input. They exercise required-row coverage and missing-path errors
through `map_problems`, as well as extraction. Existing fence tests apply
to both extraction and coverage.

The scanner follows only the delimiter-matching rule of
[CommonMark 0.31.2 section 6.1](https://spec.commonmark.org/0.31.2/#code-spans)
on each eligible line. It is not a conforming Markdown parser: multiline
spans and normalization, HTML/autolink precedence and backslash-escape
interpretation are outside its scope. Raw span content still needs a slash
and no whitespace, and trailing slashes are removed. Only lines starting
with a pipe after leading whitespace can cover required files.

## Boot scenarios

`cargo xtask test` builds the boot stage and the kernel with their
`qemu-exit` features, and a few more boot stage and kernel files built to
fail on purpose, then boots QEMU once per scenario, each on its own disk
under `target/boot-scenarios`. Each must print `BISMUTH BOOT OK` and then
its own lines on the serial port, in order, and QEMU must exit with the
expected code within two minutes. The expected lines are worked out from
the same kernel file on the development machine: its entry point, its
segments, its size and the checksum of its pages; and from the memory
QEMU is given: the map of physical memory's reach, pages and tables, and
the range the usable pages must fall in; and from QEMU's machine: the
interrupt hardware its ACPI tables describe, what its interrupt
controllers read back, and its timer's rate within a tolerance chosen
from measured runs.

The `top-page` scenario puts one byte of zero-filled memory on the last
page of the address range. The ELF reader accepts the file, then the
placement check refuses the last segment for using that page.

The seven `nvme-test-file` boots use read-only copies of the
synthetic 1 MiB disk. The host writes a controlled FAT12 volume at LBA
576. Its root is at 583. The first boot lists `HELLO.TXT` (19 bytes) and
`EXTRA.BIN` (7 bytes) in slot order, skipping a deleted slot between them
and stopping at a zero entry before a stale `STALE.TXT` record. It reads
only the contents of `HELLO.TXT`, from cluster 5 (LBA 587). The second
file occupies cluster 19 (LBA 601). The next disk has only `HELLO.TXT`.
It moves the entry from slot 0 to slot 3, after three
deleted entries, and puts different, shorter text in cluster 19 (LBA
601). The third has an empty directory. The runner checks every directory
line in order, including the count, and rejects extra lines even on a
refused volume. Listing reuses the root sector. The test checks the messages in
`docs/boot.md` and the number of reads. The first two add five reads to
the GPT's eleven (volume header, directory, both FAT entries and data).
The third stops after the directory. The host tests check absolute byte
offsets without calling the kernel reader. The volume is attached
read-only and the ordinary kernel has no file test enabled. After each
of the seven boots the runner compares the whole image with the generated
bytes before checking the serial output. A host test runs this loop with
private copies of all seven images, the middle-bus disk and both refusal
disks below. It substitutes
the boot operation to check that unchanged disks pass and a one-byte
change stops the loop, even when the serial output is also wrong.

The fourth uses QEMU's blkdebug filter to fail reads overlapping sector
587. Firmware also reads across this sector, so the error stays active.
After fifteen successful kernel reads, the data read fails. The test
requires a second reset and bus mastering off, then compares the disk
with the generated bytes. It does not test an in-flight DMA timeout or
the order of DMA operations.

The last two each flip one bit of a GPT header checksum, first on the
primary and then in a separate image on the backup. The remaining header
and its entry array let the kernel list all three partitions in seven
reads. The file test requires both copies to be sound, so it refuses the
volume before reading the file system. The test requires the refusal,
no payload, six frames kept and the queues still enabled. It compares
each image after the boot with the bytes written before it.

The seventh, `nvme-file-chain`, puts 504 copies of `A` and `Bismuth `
in cluster 5 (LBA 587) and `on disk!` in cluster 19 (LBA 601). The
next sector after the first contains `not here`. Bytes after the last
eight in cluster 19 are 0xff. The expected 64-bit FNV-1a checksum
covers exactly 520 bytes in file order. The test pins that value
independently of the kernel. It requires 19 reads: eleven for GPT, two
for the volume header and root, four for the two links in both FATs
and two for the data. The checksum demonstrates the contents and
does not authenticate them.

Only the `nvme-file-console` boot pipes input to QEMU. The kernel built
with `nvme-test-console` uses a read-only disk with a third file. After each
complete `BISMUTH KERNEL CONSOLE ready` line the runner sends one command
ending in LF. `ls` lists all three entries and the count. `cat ../BAD` is
rejected before disk access. `cat EXTRA.BIN` prints `Example`. The stale
entry beyond the end of the directory must stay invisible, so
`cat STALE.TXT` reports `STALE.TXT not found`. The next command,
`cat HELLO.TXT`, still prints the greeting. Then `cat LONG.TXT` prints
the byte count and hash followed by all 520 bytes in one quoted
`BISMUTH KERNEL FILE DATA` line. Only then does the runner send `exit`
at the next prompt.

The first 52 bytes are `BISMUTH KERNEL CONSOLE ready !!!! X64 Exception Type`.
Neither marker starts a line. After 452 periods, `Bismuth ` ends cluster 7
and `on disk!` starts cluster 21. The adjacent sector instead begins with
`not here`, and bytes beyond the file in cluster 21 are 0xff. The runner
checks the exact data and hash and rejects extra directory, file, error,
data or console lines. It expects 33 reads, eleven for GPT, two for the
listing, five per short file, two for the missing name and eight for
the long file across two clusters and both copies of the FAT.
It compares the disk bytes after boot. The usual timeout and child
cleanup still apply.

`nvme-middle-bus` requires the driver to reach the earlier NVMe controller
through its own bus mapping after walking the USB bus. The test checks
its address through Identify, both GPT copies and the final queue state,
then compares the read-only disk with the generated bytes.

`nvme-cmb` adds `cmb_size_mb=1` to the ordinary NVMe controller. The
kernel resets it and clears bus mastering. It then refuses to start
its own queues because a reset may leave the controller memory buffer
enabled. The test requires the extra BAR, the refusal and three admin
frames still in use, forbids later disk activity in the log and compares
the private read-only GPT disk with the generated bytes after boot.

`nvme-1k` sets both logical and physical block sizes to 1024 bytes.
The kernel brings up the controller and identifies it, then refuses the
namespace before creating an I/O queue. The admin queues stay enabled
and their two frames and the Identify buffer remain in use. The test
requires the refusal, zero completed reads and no GPT or I/O queue line.
The ordinary GPT bytes are for 512-byte blocks. The test compares the
read-only image after boot without expecting the kernel to parse it.

There are sixty-nine scenarios: the fifty-seven rows of the table in
`docs/boot.md`, "How it is tested", and the twelve fault scenarios after
it. The boot test fails before it boots if this count, or the one in
`docs/boot.md`, is not the number it runs, and after, if the stack
figures are not `snapshots/stack.txt`'s ("Stack figures", below). They
are a good boot, kernel files that are
missing, empty, damaged or cannot be placed, a processor without
no-execute pages, a kernel that panics, a version 1.0 hand-off refused for lacking a physical map, a damaged hand-off structure, a
hand-off structure with damaged physical map fields, one whose map base
is moved to where nothing is mapped (the kernel's first read through it
faults), a good boot with 5 GiB, memory above 4 GiB, a good boot with two
processors and room for four, a good boot whose table of tables names a
table the kernel may not read, which it skips, one whose MCFG fails its
checksum, which it skips before doing without the PCI buses, one whose
HPET table fails its checksum, which it skips before falling back to the
interval timer, one that
lists a damaged copy of the MADT before the good one, which it skips
before reading the good one, one whose table of tables names nine tables
the kernel may not read, of which it prints eight skip lines and then
the count of the rest, eighteen with devices added
to the machine (an
NVMe and a USB controller, the NVMe controller's disk a partition table
the test writes; the same with the frames the NVMe driver
takes next filled first with a stale completion queue's entries, by the
kernel's `nvme-stale-frames` feature; the same with the table's primary
header damaged, so the kernel uses the backup, and with a blank disk,
both read-only; the independent `sfdisk` image on 4096-byte blocks,
also read-only; the seven read-only file tests and the serial dialogue above; a USB controller behind a bridge
behind a root port; a second host bridge with a root port and an NVMe
controller on the buses it roots; two sibling root ports with a read-only
NVMe disk on bus 01 and USB on bus 02; a root-bus controller with a
memory buffer and a read-only disk; a read-only disk with 1024-byte
blocks), a good boot on a machine with no display
device, one whose only display is a frame buffer the kernel refuses,
three whose screen the test captures and compares (a good boot, one
that prints enough to scroll, and a fault, below), six where the
kernel cannot read the ACPI
tables (no root pointer; one at 2 GiB, past the reach with 256 MiB and in
a block the map leaves out with 5 GiB; one in the legacy hole at 640 KiB;
one at 4 KiB in mapped usable RAM; a MADT with one bit flipped), a kernel that finds no usable range
large enough for its frame tracker's bitmap, a machine without an HPET
(the timer is measured against the interval timer), one without an HPET
or an interval timer, a kernel whose timer never fires, and the
deliberate faults, all made on the kernel's own address table, two of
them through the map of physical memory, one at a lower-half address the
firmware had mapped, one into the kernel's first device mapping and one
with interrupts on. Three run with 5 GiB,
`large-memory`, `acpi-root-in-hole` and the fault `fault-read-hole`; the
rest, among them `fault-run-map`, run with 256 MiB. Every scenario whose
kernel ends normally, and every fault scenario, expects its ACPI line, its
frame tracker's line, the line for its switch to its own address table,
the line for its first device mapping and its leak test's line, with the
frames the tables took held to the tracker's counts, then its interrupt
controllers' lines and its timer's line: the HPET and the interval timer
agreeing, the tick count exact, the timer's rate within 5% of QEMU's
with from 2 to 5 measurements behind it, agreeing or not, and the ticks'
time held from below to the kernel's own floor of 70% and from above
only to 2 s, since under QEMU without acceleration how late the ticks
arrive depends on the host, not the kernel (over twelve boot test runs,
seven of them with three more QEMU boots and a release build running
alongside: rate 0.6% below to 5.7% above nominal with the calibration's
single measurement of then, the highest once past the 5% and failing
that run under load; 0.12% below to 0.13% above over 210 loaded boots
with its measurements now; ten ticks from 97 to 159 ms, every
comparison of the clocks agreeing on its first attempt;
`docs/kernel.md`, "Calibrating the timer"), then the lines of its walk
of the PCI buses, one per function QEMU's monitor lists for the machine,
with the frames the buses' mappings took held to the tracker's counts
too, then its NVMe line. With no controller found the kernel prints the
none line. On `pci-devices` the controller's line gives its first address register
sized at the 16 KiB QEMU's monitor gives (`info pci`), its registers as
the capture stored with the NVMe library has them
(`nvme/tests/data/qemu-registers.md`), and its mapping's table frames
held to the tracker's counts, then its reset's line: found enabled and
ready, CC written, disabled and not ready after, no fatal status, bus
mastering found on and left off, and the wait's time held from above
only to the controller's own bound, 7.5 s (CAP.TO), which the kernel
enforces itself, so that a loaded host cannot fail it, and from below
to 1 us, which a clock that moves at all gives (60 to 120 us measured across runs), the
only guard on which way the kept clock's counter moves, and not a tight
one (`docs/kernel.md`, "Reaching a device", "Not tested"); then its
bring-up's two lines: the controller enabled with the kernel's three
frames as its admin queues and buffer (their addresses as any address),
AQA, the command register with bus mastering and Interrupt Disable on,
CC and CSTS exactly, and three frames more in use; then what it says of
itself, held only to what does not depend on QEMU's version (the CI
runs Ubuntu 24.04's 8.2.2, the development machine 11.1.0): the serial
and the 512 KiB largest transfer exactly, as the test gives both on
QEMU's command line (`serial=bismuth0`, `mdts=7`), the model and the
firmware revision as any printable quoted string of their fields'
lengths, the namespaces as at least 1, MSI and MSI-X as absent or off,
and left enabled (`docs/kernel.md`, "Reaching a device", "What the boot
test holds them to"); each wait held
from 1 us to CAP.TO's 7.5 s, which the kernel enforces itself, so that
a loaded host cannot fail it (8 to 12 us for ready and 52 to 57 us for
the completion on the boots read); then its first read's lines, held
exactly where the kernel or the disk image decides (2048 blocks of
512 bytes, or 256 of 4096 on `nvme-4k`, as given to QEMU; the queues'
entries; the table, its partitions and the reads) and to a range where
the value is QEMU's own (the namespace's identifier and capacity, the
queues granted), with three frames more in use (`docs/kernel.md`,
"Reaching a device", "The first read"); then its
screen's line, with the frame
buffer's place in the device area and its table frames worked out from
what was mapped there before it (the NVMe controller's 16 KiB among it)
and held to the tracker's counts as well (with the NVMe driver's six
frames on `pci-devices`); and every scenario that
reaches the kernel expects the boot stage's display line, whose
resolution the screen's line repeats. `docs/boot.md`, "How it is
tested", lists them with their lines, and `docs/kernel.md` describes the
fault scenarios and the ACPI tables. Without hardware acceleration a 256 MiB boot that reaches the kernel's end takes about 3.5 s (the `timer-masked` one about 5.5 s, its wait for a tick being 2 s)
on the development machine and a 5 GiB one about 6 s; the code host's
machines have not been timed.

These firmware fixtures have usable pages below 1 MiB. The `FRAMES`
line must report at least one page held back and at most 256, the number
of 4 KiB pages in 1 MiB. The checker subtracts that count from the
firmware's usable-page total and requires the bitmap address to be at
least 1 MiB. The serial lines give no independent count of usable low
pages, so a partial holdback with consistent totals can pass.

**What the expected lines depend on.** Most expected lines hold what
the boot test controls: the kernel file, the memory, the processors and
the devices it adds. Two things it does not control shape the PCI lines.
Which functions the machine has, where they are, their IDs, classes,
header types and which address registers each has, of what kind, come
from QEMU's machine type, `q35`, and its version (the boot test was
written against QEMU 11.1.0); those are expected exactly, and a QEMU
that changes its machine's devices fails them. The addresses in the
address registers are placed by the firmware, so another firmware build,
or another processor address width that makes it place 64-bit windows
elsewhere, moves them; those are expected as any address (`[hex]`), in
every function line of every scenario. None of the registers listed is
at an address the machine fixes. The MCFG entry's base and buses on the
`ECAM` line are what the firmware wrote into the table and are still
expected exactly (`0xe0000000`, buses 00 to ff, which QEMU's firmware
has used for this machine); a firmware that moves its window fails that
line, and only that line, in each scenario that walks.

Exit code 65 means the kernel ran and printed its line, 67 that it
panicked, refused its entry state or the hand-off structure, found a
record it keeps for the whole run lent before (no scenario does), found the
map of physical memory wrong, could not read the ACPI tables, could not
track its free memory, could not switch to its own address table or map
the local interrupt controller, failed its leak test, could not set up
its interrupt controllers, measure its timer or get its ticks, could not
walk the PCI buses, or reported a fault; 35 means the boot stage reported a failure. All come from the
`isa-debug-exit` device, so a failing scenario ends in seconds instead of
waiting for the time limit. All scenarios run even when one fails. Each
prints its name and time, and a passing one the lines it matched as the
boot printed them, so where an expected line has a range or a `?`, the
value seen is shown.

The physical-map fault addresses are exact. `fault-run-map` must report
both RIP and CR2 at the physical-map base plus the frame page number from
its earlier, bounded `PHYSICAL MAP` proof line times 4096. Missing evidence
or arithmetic overflow fails. `fault-read-hole` must report CR2 at
`0xffff800080000000`: physical 2 GiB in the host's 5 GiB fixture,
independently of the kernel's hole search. Another byte or page inside
the same map is not accepted. Other fault address ranges are unchanged.

## Installed interrupt-gate policy

Before `TABLES OK`, every takeover reads the installed IDT base and
checks the actual owned static's 256 encoded gates: interrupt type `0xE`,
DPL 3 exactly for vectors 3 and 4 and 0 elsewhere, IST 1 for vector 8,
2 for vector 2, 3 for vector 18 and 0 elsewhere. The check uses independent
expectations, not the builder's privilege match or emergency-stack table.
The existing normal boot assertion therefore fails if this check reports
`TABLES ERROR` and exits with failure code 67 instead of 65.

These are not separate permanent boot scenarios. Construction faults
such as DPL 0 on vector 3, DPL 3 on vector 255, trap gates, IST 4 on
vector 8, or an installed base 16 bytes past the owned table are rejected
before `TABLES OK`; the normal scenario then fails.

`cargo xtask mutate --file kernel/src/takeover.rs` refuses this file:
no host test compiles it. Host mutation testing provides no coverage of
these hardware-only checks. The boot check detects policy mismatches;
it does not exercise ring 3, hardware DPL enforcement, the IDTR limit,
or NMI or machine-check delivery.

## The screen

The host regression `cargo test -p xtask kernel_mirror` compiles the
actual mirror module, including `show`, with hardware screen setup excluded.
One test uses its existing static through Early, Shown and Off: split
pieces become complete early lines, normal calls release the flag, text
arriving with the flag held is neither collected nor dispatched, a later
line succeeds, and Off stops collection. The held flag is set with no
reference into the static alive, so removing the refusal guard during
mutation testing cannot alias a live mutable borrow.

The same sequence fills the early buffer, checks exact retained/lost byte
counts and truncated replay with its added newline, and checks that an
unfinished line survives `show` without drawing until completed. A second
`show` clears a fresh dirty console and returns zero replay counts; later
complete lines draw there. Both consoles have bounded pixel and grid
allocations safely lent for the static lifetime. Pixel snapshots are copied
under the ordinary flag through the display library's existing host
read-back API; no backing alias or reset is kept. Explicit expected text
rendered by an independent local console supplies the pixel oracle, with
separate cursor, count and background checks. This tests mirror integration,
not the renderer independently. It does not exercise serial-before-screen
integration, actual fault or interrupt delivery, multicore ordering,
frame-buffer mapping or grid lending; the helper tests and QEMU scenarios
remain.

Three scenarios look at QEMU's screen, not only the serial port. Their
kernel files are built with the `wait-at-end` feature, which makes the
kernel halt at its last line instead of making QEMU exit, so that the
screen stays as it was drawn: `screen`, a normal boot; `screen-scroll`,
a normal boot whose kernel is built with `screen-scroll` too and prints
forty lines more just before its last (`screen::scroll_line`, seven
lines wrap at 200 characters and the fortieth is 545, crossing the
512-byte line buffer), so that with the boot's
own lines the 50 rows scroll many times; and `screen-fault`, the
`fault-invalid-opcode` fault, whose `FAULT` line must be on the screen
as well. QEMU runs with no window, as always; the test
listens on a free port of the loopback address and starts QEMU with
`-monitor tcp:127.0.0.1:<port>`, so QEMU's monitor connects to the test
and no port has to be guessed free. Once the serial output has the
scenario's last line (`BISMUTH KERNEL OK`, or the `FAULT` line), the test
asks the monitor for `screendump`, which writes the display as a binary
PPM file, until two pictures in a row, 0.3 s apart, are the same, at most
20 times after the first (the kernel draws a line just after its newline
has gone to the serial port, so the first can be a moment early); that
decision, `screen::settle`, has a unit test of its own. Then it sends
`quit`; QEMU then exits with 0, which those three
scenarios expect. The picture is kept in `target/screen/<scenario>.ppm`
for a person to look at.

Before each capture the runner removes any previous picture. If removal
fails for a reason other than a missing file, the runner stops before
sending the command. Otherwise a failed write followed by a monitor
prompt could make an old picture look current. Host tests use a private
directory and a loopback monitor to check replacement, a missing output
and a destination that cannot be removed. On Windows they also hold a
previous picture open for reading while blocking replacement.

The test then renders, on the development machine, everything the kernel
printed on the serial port from `BISMUTH KERNEL TABLES OK` on, carriage
returns taken out and what came before the `SCREEN` line cut as the
kernel cuts its early text (`as_drawn`, through the kernel's own
`screen::Early`: none is cut today, the `SCREEN` line's `lost=0` holds
that), with the `display` library's `ReadingConsole`, in QEMU's mode
(1280 by 800, blue-green-red), at the scale and in the colours
`kernel/src/screen.rs` picks (it is compiled into `xtask` for that), on a
cleared console, and compares the two pictures over every pixel of the
screen, exactly: the format has eight bits for each colour, so nothing is
lost between the frame buffer and the picture. On a difference it says how
many pixels differ and where the first is, and writes the expected
picture beside the captured one as `<scenario>-expected.ppm`. Both sides
use the same scale and colours, so the comparison does not check that
choice, which is the owner's; it checks that the kernel draws exactly its
lines, in order, from the top left, the ones printed before the screen
was ready included, and nothing else. The reading console is the console
as it was before it kept a grid of cells (`display/src/reading.rs`): it
draws each glyph its own way, one filled square for each of its pixels,
and scrolls by moving the pixels of the cells up, so it shares no code
with the kernel's console's grid, scroll or glyph drawing, and a mistake
there is in the captured picture and not in the expected one. It exists
only with the library's `read-back` feature, which the kernel does not
turn on. Broken on purpose so that the kernel
drew its early text without its first character, the `screen` scenario
failed (`xtask/src/screen.rs` holds the reading, rendering and comparison,
with unit tests of their own).

The `no-display` scenario boots the normal kernel on a machine with
`-vga none`: QEMU's firmware then has no Graphics Output Protocol, the boot
stage's line says so, and the kernel says it has no display and ends
normally on the serial port. The `ramfb` scenario boots it with `-vga none
-device ramfb`: the firmware's frame buffer is then in the machine's
memory, in a 2 MiB block the map of physical memory maps, so the kernel
prints its `SCREEN ERROR` line for that refusal and ends normally on the
serial port only; it is the one scenario that reaches a `SCREEN ERROR`
line.

The screen comparison did not change with the line buffer (the mirror
now draws a line only once it is whole on the serial port): the kernel's
lines all end in a newline before the capture, so the same text reaches
the console, and both `screen` and `screen-fault` compared equal.

Nor did it change as the timer's, the PCI walk's and the NVMe lines came
before the screen: a normal boot's lines from the tables' line on fit
the 160 by 50 cells without wrapping or scrolling (`screen-fault` adds
its `FAULT` line, still inside the 50 rows), and what it replays from
before the screen was ready fits the 4 KiB buffer, none lost. How many
bytes each boot replayed is its `SCREEN` line's `replayed=`, which the
boot test's output shows; it is not in a snapshot, since it moves by one
between runs of the same build, as the digits of the timer's line do.

With the console's grid (`docs/kernel.md`, "The screen") the kernel no
longer reads the frame buffer, and `screen-scroll` was added so that a
compared picture has scrolled. Counted from a run with the NVMe line and
the `ACPI` line's new fields merged in: it draws 64 lines from the
tables' line on, the boot's 24 and its forty, of which the eight of 200
characters wrap once, so 72 rows of the 50 and 23 scrolls. All three
compared equal, `screen` in 3.0 s, `screen-scroll` in 11.8 s and
`screen-fault` in 2.9 s. The display library's unit tests hold the
console's picture, over 400 random texts and some chosen ones, to the one
the reading console gives, byte for byte.

The expected picture was at first drawn with the same console the kernel
uses, so a mistake in its scroll was in both pictures: a review broke the
scroll three ways (rows moved up two, the bottom row not blanked, the
changed cells not drawn) and `screen-scroll` passed each time. Drawn with
the reading console, it failed each time, with 102,143, 29,513 and
105,599 pixels different; `screen` and `screen-fault`, which do not
scroll, passed, as they should.

## The kernel file

Two steps of `cargo xtask check` look at the kernel file itself:

- `kernel file` runs the ELF reader and the placement rules on the lean
  kernel file on the boot disk, and checks that it loads the same pages as
  the full file kept next to the build (`docs/boot.md`, "The kernel file").
- `reproducible kernel file` builds the kernel again in a copy of the
  repository in the system's temporary folder, and fails unless the
  linker's file, the full file and the lean file are the same bytes as the
  ones built here. It takes a few seconds.

## DMA frame clearing on the host

`cargo test --package xtask device_frame_lend_clears_every_byte_of_a_dirty_frame`
runs the real `kernel/src/dma.rs` lender. The private fixture in
`kernel/src/physical.rs` owns an aligned frame filled with nonzero bytes,
allocates its token through the real tracker, and checks all 4096 settled
bytes independently before any device writes. It detects removing both
clear and read-back loops and narrowing both to leave stale tail bytes,
even without a boot. The `nvme-stale-frames` boot independently checks
the three I/O frames before the controller gets their addresses. The
fixture substitutes host backing for the proved physical map; it does not
verify DMA ordering, hardware coherency, read-back failure on faulty
memory, or every storage queue's use of the lender.

## Mutation testing

A test that passes proves little until it has been seen to fail. `cargo
xtask mutate` breaks the code in one small way, builds it, runs the tests,
puts the code back, and does the same for the next change, then reports
each change no test noticed. The implementer runs it on the code it wrote
and the verifier on the code it checks, in place of breaking the code by
hand or with a script of their own, for every change it can make; the
changes it cannot make (see "What it cannot do") are still made by hand.

```sh
cargo xtask mutate --package bismuth-timers               # a library's own tests
cargo xtask mutate --file gpt/src/lib.rs --lines 400-460,520-530  # only the new lines
cargo xtask mutate --file kernel/src/physical.rs          # tested through xtask
cargo xtask mutate --package bismuth-gpt --only compare,guard --limit 30 --seed 4
cargo xtask mutate --package bismuth-gpt --list           # what it would change
```

`--package` takes a package's source files: those its crate roots reach
through `mod` declarations, without `#[cfg(test)]` modules, `tests.rs`
files and anything in a `tests` folder; `--file` takes one of them. The
tests are `cargo test --package <its package>`, except for a file that
`xtask` compiles in through a `#[path = "..."] mod <module>;` declaration,
under `#[cfg(test)]` or not (see the top of `xtask/src/main.rs`): those run
as `--package xtask <module>`, under the module's name, which need not be
the file's (`kernel/src/physical.rs` runs `--package xtask kernel_physical`,
`boot/src/leave.rs` `--package xtask leave`). A file compiled in under
several modules runs the tests of each, as `--package xtask -- <module>
<module>` (the test program runs a test whose name holds any of them). The
command finds these by reading the declarations in every file of `xtask`,
its test code included, with the path in a plain or raw string and with `/`
or `\` between names, so a new one needs no change to it; it misses one
inside an inline `mod { ... }`, one under `cfg_attr`, and a path or a
whole declaration a macro makes. A file whose only declaration is one of
those is refused as compiled in nowhere that the command can see; a file
with another declaration it does read runs that module's tests and leaves
the missed module's out, without saying so. A file of a package that builds only for its own target (one missing
from `default-members` in `Cargo.toml`: `boot` and `kernel`) that `xtask`
does not compile in is refused, since no host test builds it and only the
boot test exercises it. Naming that package with `--package` for a file
`xtask` does compile in is refused too, with the modules to use instead.
The first line of the output names the tests and why
they were chosen. `--test "<arguments>"` gives other arguments for `cargo
test`, and is taken whatever the default would have been, refused file
included. With an explicit `--file`, it also allows a test-only helper file
(for example, `--file xtask/src/skills.rs --test "--package xtask skills::"`),
including a `tests.rs` file or one in a `tests` folder. The file must still
be a Rust file git sees in the repository and belong to the selected package.
The scanner still excludes `#[test]` bodies and items under a test-only `cfg`
inside that file; helpers must be outside those items. Package selection
continues to exclude test-only files even with `--test`. The caller must choose
tests that compile and exercise the helper; code those tests do not build
comes back as not noticed. `--only` and `--lines` narrow the changes. `--lines` takes one
range of lines or several separated by commas, and may be given more than
once; the ranges are merged where they overlap or meet, and a range that
is reversed, starts at 0 or ends past the file's last line is refused.
With `--lines` the output says how many changes of the file (of the kinds
`--only` names, if given) lie outside the ranges, so a partial run reads as
one. `--limit` with an optional
`--seed` (1 if not given) takes a
sample, the same one every time for the same arguments. `--timeout` bounds
one test run in seconds; by default the limit is five times the unchanged
run's time, and at least 10 seconds. `--stop-at-first-failure` takes the
fast path described under "When a change counts as noticed". `--list`
prints the changes and runs nothing.

### The changes

| Kind | What it does | What it leaves alone |
|---|---|---|
| `compare` | `<` and `<=`, `>` and `>=`, `==` and `!=`, each for the other | `<` and `>` around generic arguments (`Vec<u8>`, `::<T>`, `fn f<T>`), `->`, `=>` |
| `arith` | `+` and `-`, `*` and `/`, `+=` and `-=`, `*=` and `/=` | A sign (`-x`), a dereference (`*p`), `*const` |
| `method` | `checked_`, `wrapping_` and `saturating_`: `add` and `sub`, `mul` and `div` | Other methods, and a function of that name not called as a method or path |
| `logic` | `&&` and `\|\|` | `&&x` (a reference to a reference), `\|\| x` (a closure) |
| `bool` | `true` and `false` | |
| `not` | A `!` that negates (logical or bitwise) removed | `!=`, a macro's `!`, `-> !` |
| `int` | An integer literal: 0 made 1, any other made one more and one less, in its own base and digits | Array lengths and repeat counts (`[u8; 4]`, `[0; 4]`'s 4), tuple fields (`t.0`), generic arguments, attributes, floats |
| `shift` | `<<` and `>>`, `<<=` and `>>=` | `>>` closing two generic argument lists |
| `guard` | `if <condition> { return ...; }` removed, when the block is that one statement, there is no `else` and the condition has no `?` | `else if`, a block of several statements, an `if` used as a value |
| `return` | `return Err(...);` or `return None;` removed, as a statement | One that is the whole of a guard (that is `guard`), one in a match arm (`=> return Err(...)`) |

It never changes `&`, `|`, `^` or `%`, nor their assignment forms, and
`%` is not swapped with `/` or `*`.

Nowhere does it change comments, doc comments, strings and characters in
any form, attributes, an item or statement under `#[test]` or under a
`cfg` whose condition requires `test`, a `const` assertion (`const _: () =
...`, `const X: () = ...`, a `const { ... }` block), `macro_rules!`
definitions, or the type-only parts of the code: function signatures,
`impl` and `trait` headers, `where` clauses, `struct`, `enum` and `union`
items, `type` aliases and `use` declarations. A condition requires `test`
when it is `test` or `all(...)` with such a condition among its own:
`#[cfg(test)]`, `#[cfg(all(test, feature = "x"))]`. Code under
`#[cfg(any(test, ...))]` or `#[cfg(not(test))]` is built outside the tests
too, so it is changed. A test-only block statement, `#[cfg(test)] { ... }`,
hides that block only.

It reads the source with a scanner of its own, not a parser, so a `<` after
a name that looks like a type (a capital and a small letter, a single
capital, a primitive type) is taken as generic: in `Kind::A < x`, and in
`N < x` where `N` is a const generic parameter, the comparison is wrongly
left alone (`x < N` is changed), and a guess the other way makes a change
that does not build, which costs only time. A comparison right after a
block is left alone too: `unsafe { a } < b`, `if c { 1 } else { 2 } < 3`.

### Where it works, and what that costs

It never writes in the working tree. It keeps a copy of the repository in
`target/mutate/repo` that holds exactly the files git sees (tracked, and
untracked but not ignored), so an uncommitted change is tested as it is;
each run first refreshes it, writing only the files that differ and
removing those git no longer sees. The copy is a git repository of its
own, since some of `xtask`'s tests list the files with git. It builds in
the copy's own `target` folder, so the caller's build is not disturbed.

What keeps it out of the working tree is checked on the real paths, not
their text. It makes each folder from `target` down to the copy itself and
refuses to start if one of them is a link; it then resolves the copy's real
place and refuses it unless it lies inside the real `target` folder and is
neither the repository nor a folder that holds it, nor anywhere in the
repository outside its `target` folder (so `target` may itself be a link to
another disk, but not to a folder of the repository). Inside the copy it
refuses to write, remove or list through a link: every folder on a file's
way and the file itself must be real, and `target/mutate/repo/target` and
`.git` must not be links. A path with `..` in it is refused. A link is a
symbolic link, and on Windows also a junction or any other reparse point
(read from the file's attributes, without following it); on Linux and
macOS a symbolic link. A bind mount on Linux is not a link and is not
detected. Remove a link it names and run again.

The first run builds the packages the tests need from nothing (on the
development machine about 1 s for `bismuth-timers` and 4 s for `xtask`);
later runs rebuild only what changed.

One run at a time per checkout: a run takes the lock `target/mutate/lock`
(created only if it does not exist, naming the run's process, its start
and the test program it is running) and removes it at the end. A second
run stops at once with `mutate: not started: another run, process <id>
..., holds .../lock` and exit code 2. A lock left by a run that was killed
is found to name a process no longer running (by `tasklist` on Windows
and `/proc` on Linux, checking the program's name too, so a reused
process id is not mistaken for the run; by `kill -0` on any other Unix,
which gives no name, so there a reused process id is taken for the run
or the test program: the lock then looks held, or the wrong process
would be stopped, and the command is not meant to be used there until
that is closed), and the next run says
`mutate: taking over ..., left by process <id>, which is no longer running`
and goes on.

Each change is written in the copy, built with `cargo test --no-run`,
which rebuilds only the changed package and what depends on it, and its
test programs run directly, one after another, each to its end. Before any
change it runs the tests unchanged, and stops if they fail or do not
build; it then times one rebuild and says how many changes there are and
about how long they will take.

Running every test to its end is what makes the verdicts true, and it
costs: on `bismuth-timers`, whose slowest test takes about 2.5 s, a change
took 3.2 s on average in the default mode (34 min 15 s for all 643)
against 1.3 s with `--stop-at-first-failure` (14 min; running the
failed test alone to confirm it adds about 0.5 s to an early stop), and the two
gave the same verdict for every change. On a package with a slow test, narrow the run: `--lines` to the lines that
changed, `--only` to the kinds that matter there, or `--limit` for a
sample; on a library whose tests are pure (they leave no file or other
state behind) the fast path is safe to use.

A run stopped at any point, by Ctrl-C or by killing it, leaves the working
tree as it was; the copy may be left holding one change, and the next run's
refresh puts it back. Without `unsafe` the tool cannot tie the lives of
the processes it starts to its own, so a hard kill of the tool can leave
its test program, and what that started, running until the next run or
until it is stopped by hand: the next run finds the program named in the
lock it left and, if it still runs, says `the test program that run
started, process <id> (...), is still running: stopping it and every
process it started`. A `cargo` build it started ends on its own. A test
run past its limit is killed with every process it started (`taskkill /T`
on Windows; on Linux and macOS each descendant found with `pgrep -P`).

### When a change counts as noticed

By default a change counts as noticed only when a test program ran to its
end and exited with a failure status. The name in `noticed by <test>` is
the first test its output named as failed (`test <name> ... FAILED`), read
only to name it: a test that prints such a line itself and passes does not
make a change noticed.

`--stop-at-first-failure` is faster and less certain. It kills a test
program as soon as its output names a failed test, then runs that test
alone (`--exact`) to its end and counts the change as noticed only if it
fails again; the report line then ends `(fast path: stopped there, then
failed alone)`. If the test passes alone, the whole program runs again to
its end and its status counts. It kills tests mid-way, so a test that
leaves a file, a lock or other state behind when stopped can make a later
test fail, alone or not, and a change no test notices can be reported as
noticed: do not use it with such tests. The next run's refresh removes the
files such a test left in the copy.

### Reading the report

Each change gets one line as it finishes, with the file, the line, the
kind, the line before and after, and one of:

- `noticed by <test>`: a test program ran to its end and failed (with
  `--stop-at-first-failure`, possibly `noticed by <test> (fast path: ...)`);
- `NOT NOTICED`: every test program ran to its end and passed;
- `did not build: <the first error line>`: the change does not compile, so
  it says nothing about the tests, and is not counted as noticed;
- `timed out`: the tests ran past the limit, as when a loop no longer ends.

A change that does not build may also mean the copy itself no longer
builds, as with a build script that breaks: then every later change would
read `did not build` too. So after two changes in a row that do not build,
and once at the end if any did not, it builds the copy unchanged; if that
fails it stops with `mutate: stopped: the copy no longer builds with the
code unchanged, after <n> of <m> mutations ...` and the first lines of the
build's error.

The end has the counts, with the changes that did not build counted as not
tested, and the changes no test noticed as a list to paste into a pull
request. A change not noticed is a gap in the tests or a change that makes
no difference (an equivalent mutant: `a > b` and `a >= b` choosing the
larger of two numbers); say which, and test the gaps. A `noticed by <test>`
where that test does not run the changed code deserves a second look: it
can be a test that fails for a reason of its own.

The exit codes:

- 0: the run completed, whatever the counts, or `--list` listed;
- 1: the tests fail or do not build with the code unchanged, the copy
  stopped building unchanged during the run, or any other error, such as a
  file it cannot read, git failing, or a copy refused for a link;
- 2: a mistake in the arguments, or another run holds the lock.

### What it cannot do

- It sees only the changes above, one at a time. It does not drop one
  condition of several (`a && b` to `a`), delete statements in general,
  remove a call or a `match` arm, narrow a range (`mbr` to `mbr[..510]`),
  swap arguments, change `&`, `|`, `^` or `%`, or change a value a test
  reads from a file. Those are still made by hand, in a scratch copy and
  never in the working tree. A gap it cannot express is still a gap: on
  `bismuth-gpt` it did not find three of the four gaps its verifier found
  by hand for this reason.
- It runs the unit and integration test programs, not documentation tests.
- A change in code that no test build compiles, such as `#[cfg(not(test))]`
  code, is never tested, so it always comes back as not noticed.
- It is not a step of `cargo xtask check` and the CI workflow does not run
  it: one package takes several minutes (`bismuth-timers` has 643
  changes), and more on a slower or busier machine, too long for every
  pull request.
- A boot scenario cannot be the test: the tests must be `cargo test`
  programs.

## The font's stored rendering

The display library's unit tests draw a sample text with the library and
compare it, pixel for pixel, with `display/tests/data/sample.txt`, which
holds the pixels as rows of `#` and `.`. A change to a shape or to the
drawing fails the test, and once it is meant, the difference in that file
shows which shapes changed and how. To store a new rendering, run
`cargo test --package bismuth-display` with `BISMUTH_UPDATE_SAMPLE=1` and
commit the file. How the font looks is the owner's call: a picture for a
person, `target/display-sample.ppm`, comes from
`cargo test --package bismuth-display -- --ignored picture`.

## What `cargo xtask check` prints

Each step prints one line starting `check: <step>: `, among the tools' own
output: `ok`, `ok, <note>`, `NOT RUN: <where it looked for QEMU>` or
`FAILED: <reason>`. Every further line of a reason starts `check: <step>: `
too. A step that panics has failed, with the reason `panicked: <message>`.
The last line is the verdict: `check passed` (exit code 0), `check FAILED
at <step>` (1), or, when only the boot test could not run for lack of QEMU,
`boot test NOT RUN: QEMU is not installed` (3).

With `BISMUTH_REQUIRE_QEMU` set, a missing QEMU fails the check instead.
Any value but empty and `0` sets it, `false` among them. The CI workflow
sets it to `1`.

The unit tests in `xtask/src/check_tests.rs` hold the list of steps to the
workspace: each package built for the development machine has its unit
tests and its lints with `--all-targets`, the boot stage and the kernel
their lints for their own targets with and without `qemu-exit`, and every
lint step ends with `-D warnings`. Each `cargo` step must have exactly one
of those argument lists, with the targets written in the test itself, so a
test step given `--no-run` or a lint for the wrong target fails. Each of
the check's own steps names the rule it runs (map, footprint, kernel file,
reproducible kernel file, boot test). One test holds each rule to the part
of the rule table it calls, and another holds each entry of the real table
to the function it must be, compared by address so the slow ones do not
run. A bounded subprocess test calls actual `check()` with a thread-local,
test-only replacement for its runnable steps: a successful step followed by
a controlled missing-QEMU boot step. It checks the real environment read,
forwarding, output and exit status for absent, empty and `0` values (exit
3), and `1`, `false`, `00` and ` 0` (exit 1). Before calling `check()`, the child
calls the real QEMU lookup from the rule table. It must return the exact
`BISMUTH_QEMU` path supplied to the child, including spaces, even though
it cannot exist under the test executable. Only the child's environment
and panic hook change. This test does not start QEMU, exercise fallback
discovery or check boot child registration.

Another child calls the real boot rule with no workload replacement. It
uses its own executable as the QEMU lookup result and a path beneath
that file as the build program. It checks the Unicode `CARGO` value
before dispatch so there is no fallback to the installed program. The
rule must report that it could not start the build. The parent requires
the child's confirmation within ten seconds. This covers entry into the
boot workload and failure propagation. It does not check later builds or
start QEMU.

A separate subprocess calls actual `check()` with its real plan. At the
entry to `runnable`, a replacement used only by this test thread records
each step's name and action and checks the addresses of all six supplied
rule functions. It returns work that only records when it runs and reports
success, before `runnable` reaches its normal action-to-work conversion.
The recorded calls and executions must match a separately specified ordered
plan, which is also checked against the workspace and allowed command
arguments. The parent checks every report and the success verdict.

Before entering `check`, the helper calls `runnable` once and discards the
returned work. The recorded call must show that the replacement is active;
removing it therefore fails before recursive cargo, build or QEMU work can
start. The parent runs only this helper, which is excluded from ordinary
test runs, with one test thread and a ten-second limit. It requires separate
entry and completion lines. This checks the plan and rule functions passed
to `runnable`, and the order and completeness of executing its returned
replacements. It does not exercise `runnable`'s normal conversion body,
the actual rule bodies, command-line command selection, or the external
programs those steps would start. The initial probe cannot prevent a fault
that bypasses the replacement selectively after the probe.

A separate host test calls `check_snapshot()` itself. Each call takes a
report result and a private file path from that test thread. It checks
matching reports with different line endings, the stored and current
values in a mismatch, a missing file and a failed measurement. It uses
the real file reader and comparison. Only the full check builds the image
and compares its measured report with the repository snapshot.

The kernel file rule also has a host test. It calls `check_kernel()` with
two private paths supplied once per call on the test thread. The real
reader and page comparison accept the distinct full and lean fixtures.
Changing a loaded byte in the still-valid full file must report different
pages. Removing the full file must name its path in the read error.
This test exercises neither the build nor the choice of production paths.

A host test of `check_reproducible()` supplies private source and copy
folders and a stand-in for the two kernel builds. The rule copies a
source marker, reads the three outputs from each folder, compares their
bytes and removes the copy. The test checks the ordered summary for equal
files, a one-byte change without a size change in each output separately,
a failed second build and a missing file in the copy. It requires cleanup
in every case. Only the real builds check compiler reproducibility and
the remapping of build paths.

A separate bounded subprocess calls actual `check()` with a passing step
then a named panicking step. The latter registers a waiting `git hash-object
--stdin` child in actual `CHILDREN` and observes that exact process ID (PID) still live.
A test-only, thread-local observer reads the statuses returned by the
hook's `stop_all`, emitting a unique proof line only for that PID's waited
unsuccessful status. It performs no cleanup and does not panic. The parent
requires the proof before the exact active-step failure verdict and exit 1;
it runs only the exact ignored helper, with one test thread and separate
marker lines. Killing a timed-out helper closes git's input as fallback
cleanup, which cannot supply the waited killed-child proof. This covers the real hook's wiring in the
host test build, not the production abort profile, actual `boot()` child
registration, or a real QEMU hang.

A native child writes a quoted firmware exception marker in a file
message and stays alive briefly. The boot loop must let it finish. In a
second run the child also writes a real report prefix in two pieces
after a newline. The runner must stop it without waiting for a final
newline, identify the report instead of the quotation and leave no
registered child. Only the start of the stream and the byte after LF
start a line. A carriage return alone does not.

A bounded subprocess calls actual `boot()` with only command preparation
replaced by a test-only, thread-local override. It starts one exact ignored
native test helper, whose readiness file names its PID, and observes that
same child still live in global `CHILDREN`. The post-registration observer
calls existing `stop_all`, requires that PID's waited unsuccessful exit and
an empty registry, then prints the proof required by the parent. No QEMU
discovery, firmware copying, monitor or device work runs; capture is absent.
This tests boot registration, not hook installation again. The helper's
natural ten-second expiry and fallback release both succeed, so neither
supplies the killed-child proof. Readiness has a five-second deadline and
the outer helper a fifteen-second deadline; output goes to regular files
so collection does not wait on inherited pipe handles. Failed or forcibly
killed tests can leave a small temporary directory; a native child whose
registration is lost ends by its own deadline even if fallback cannot run.

A panic in `check` or `test` stops the QEMU process that is running before
the program ends. If the child-process list is locked when the panic hook
runs, cleanup skips it to avoid waiting forever for a lock held by the
panicking thread. With `panic = "abort"` nothing is dropped on a panic, so
without this, QEMU outlives xtask when its guest has stopped printing:
shown with a firmware that has nothing to start, and to be expected of a
hung boot. A guest still printing ended QEMU by itself in every try, once
its output had no reader.

The boot-test entry has a separate subprocess regression in
`xtask/src/check_tests.rs`. An ignored helper calls the real
`test(false)` with a thread-local, test-only boot workload that registers
a live waiting git child and then panics. It checks that the installed hook
cleared the child before its fallback cleanup, and prints a completion
marker only after that check. The parent bounds its wait and requires both
success and the marker. Removing the installation call fails this test;
fallback cleanup still stops the child. The parent installs no hooks and
changes no environment variables. This covers the unwinding test executable
and the test-entry installation, not production abort behavior, the check
entry's installation, or boot's child-registration wiring.

## Rules

- **Nothing merges with a failing check.**
- **Failing first.** Every change comes with a test that is shown to fail
  without it and pass with it.
- **Every bug gets a regression test before its fix.**
- **A flaky test is a bug.** It is fixed or deleted, never retried until it
  passes.
- **Tests are reviewed like code.** A test that cannot fail is worse than no
  test, because it looks like protection.

## Before-and-after snapshots

A normal test asks whether a feature worked. A snapshot asks what the feature
left behind. The system reports its state as plain, sorted text; the expected
report is stored in the repository; every pull request shows the difference,
and each changed line has to be explained. Growth nobody explained fails the
check.

The footprint and stack figures snapshots exist; every other snapshot
below is planned, and each arrives with the feature it measures.

### Footprint (in place)

`cargo xtask snapshot` builds the boot image and prints the footprint report.
`cargo xtask snapshot --update` prints it and also stores it in
`snapshots/footprint.txt`. The stored file is the expected report, and it is
committed like any other file.

The report is sorted `key: value` lines. Today it holds:

- `boot image bytes`: the size of the built boot image, `BOOTX64.EFI`, the
  file the firmware loads.
- `kernel file bytes` and `kernel loaded pages`: the size of the lean
  kernel file the boot stage reads, `KERNEL.ELF`, and how many pages its
  segments take once placed, for the kernel built without test features.
- `third-party packages`: how many packages in `Cargo.lock` come from outside
  the repository. The project has no dependencies, so this is 0.
- `unsafe blocks in <file>`, `unsafe fn declarations in <file>`,
  `unsafe attributes in <file>`, `unsafe extern blocks in <file>` and
  `unsafe impls in <file>`: for each Rust file under `boot/src`,
  `kernel/src`, `acpi/src`, `apic/src`, `descriptors/src`, `display/src`,
  `elf/src`, `frames/src`, `gpt/src`, `handoff/src`, `nvme/src`,
  `paging/src`, `pci/src` and `timers/src`,
  how many `unsafe { ... }` blocks, `unsafe fn` declarations, `#[unsafe(...)]`
  attributes (such as `#[unsafe(no_mangle)]` and `#[unsafe(naked)]`),
  `unsafe extern` blocks and `unsafe impl`s it contains. `unsafe` marks code
  the compiler cannot check for memory safety, so its count is a rough
  measure of how much code has to be trusted by hand.

`cargo xtask check` builds the image again, makes the report and compares it
with the stored one before it runs the boot test. If they differ, the check
fails and prints every line that changed: a line that was only in the stored
report starts with `-`, a line that is only in the new one starts with `+`.
A changed value shows as the old line above the new one:

```text
- boot image bytes: 12288
+ boot image bytes: 12800
```

If the change is intended, run `cargo xtask snapshot --update`, commit the new
`snapshots/footprint.txt`, and explain each changed line in the pull request.
If it is not, remove whatever caused it.

Limits to know about:

- The boot image is padded to a multiple of 512 bytes, so its size only
  changes in steps of 512. Growth smaller than that can go unseen. The unsafe
  counts do not have this limit.
- `unsafe trait` declarations are not counted; there are none yet.
- The counter reads source text, so `unsafe` written out by a macro (a piece
  of code that generates code) is not seen.
- Planned: the work needed to reach the first line of output. It is not
  measured yet.

### Stack figures (in place)

Four of the kernel's lines say how deep below its top its 64 KiB stack
went during one step, as `stack=<bytes>`: `PHYSICAL MAP` (the proof of
the map), `ACPI` (the reading of the ACPI tables), `TIMER` (from the
calibration to the last tick, interrupt frames included) and `PCI WALK`
(the walk of the PCI buses); `docs/kernel.md`, "How deep the stack
goes", says how. Each includes `kernel_main`'s own frame, so a change to
what that function keeps usually moves all four, though not always by
the same amount. The boot test holds each to a
bound well above it (`PROOF_STACK_LIMIT`, `ACPI_STACK_LIMIT`,
`TIMER_STACK_LIMIT` and `WALK_STACK_LIMIT` in `xtask/src/main.rs`), so
that only a step that grows much deeper fails there.

The figures are in `snapshots/stack.txt`, which `cargo xtask test
--update` writes once every scenario has passed. For each figure it
gives the value most scenarios share, then each scenario whose figure
differs, by name (the `fault-read-hole` and `screen-scroll` kernels are
builds of their own, most likely with a slightly different
`kernel_main` frame), then
the deepest, where it was seen and how far it is under its bound; then
each scenario with the figures it prints (`all`, `none`, or their
names). A build gives the same figures on every run. A separate file and
not lines of `snapshots/footprint.txt`: the footprint is measured from a
build, without QEMU, and these only by booting.

`cargo xtask test`, and so `cargo xtask check`, compares them once every
scenario has passed, and fails with a line for each figure that moved:

```text
check: boot test: FAILED: the stack figures differ from snapshots/stack.txt:
check: boot test: TIMER stack in screen-scroll: <bytes> in snapshots/stack.txt, <bytes> now (+32)
```

When the value most scenarios share moved, that is one line (`ACPI
stack, the value most scenarios share: ...`), and after it a scenario is
named whenever its own figure moved by another amount than the shared
value did, with its old and new figure, or, if its figure stayed where
it was, saying it did not move; a scenario whose figure moved by exactly
the shared value's amount is not named, so a change that moves every
figure alike prints one line a figure. When the shared value did not
move, a scenario is named if its figure moved. A scenario added or gone,
or a figure a scenario started or stopped printing, is a line of its
own. A
failure says the stack use changed, not that it is too deep, which is
what the bounds catch. If the change is intended, run `cargo xtask test
--update`, commit `snapshots/stack.txt` and say in the pull request why
each figure moved; if it is not, find what grew.

The `SCREEN` line's `replayed=` is not in the snapshot: it moves by one
between runs of the same build. The boot test holds it from 1 to the
4 KiB buffer and shows each boot's value.

### Performance

| Snapshot | What it shows |
|---|---|
| Kernel memory | Pages in use per component, and a count of every live kernel object by type |
| Exact leak test | An operation repeated a thousand times must return every counter to where it started. The first is in place: the kernel's frame tracker, on every boot (`docs/kernel.md`, "Free memory") |
| Crossing counts | Messages and process switches each operation takes, such as opening a file |
| Instruction counts | Processor instructions an operation executes, which is repeatable where timing is not |

### Security

| Snapshot | What it shows |
|---|---|
| Attack surface | What a change adds: unsafe blocks, system calls, message interfaces, components trusted to share memory with the core, dependencies |
| Permissions | What each process is allowed to touch, before and after an operation |
| Memory map | No memory both writable and executable; no program able to see kernel memory or another program's memory unless it was shared on purpose |
| No leftovers | Memory freed by one process holds none of its contents when handed to another |
| Crash and recover | After a driver is killed and restarted, the snapshot matches the one from before |

## Evidence in a pull request

A pull request does not say "tested". It shows the commands that were run and
what they printed, including the new test failing before the change and
passing after. It says plainly what was not run. The template in
`.github/pull_request_template.md` has a section for this.
