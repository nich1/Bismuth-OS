# How Bismuth is tested

The aim is that a mistake is caught by a machine before a person has to
notice it. Every kind of test is a `cargo xtask` command, so a developer, an
agent and the pull request checks all run exactly the same thing.

## The layers

| Layer | What it catches | When it runs | Status |
|---|---|---|---|
| Compiler and lints | Type errors, undocumented unsafe code | Every build | In place |
| Unit tests on the development machine | Logic bugs in code that needs no hardware | Every pull request | In place for `xtask`, every library, and the parts of the boot stage and the kernel that need no hardware |
| Boot scenarios in QEMU | The system not working end to end | Every pull request | Thirty-seven scenarios, below |
| Before-and-after snapshots | Growth nobody explained | Every pull request | One snapshot, footprint; the rest planned |
| Mutation testing | Tests that still pass when the code is broken | Nightly, and on changed code | Planned, once the kernel has unit tests |
| Miri | Undefined behaviour in unsafe code | Every pull request | Planned, with the first unsafe data structure |
| Fuzzing | Crashes on hostile input | Nightly | Planned. The ELF reader, the hand-off reader, the ACPI reader and the GPT reader each have a fixed-seed corruption test among their unit tests |
| Proofs | Core rules holding for every possible input | Every pull request that touches the core | Planned, with the memory manager |
| Benchmarks with thresholds | Slowdowns | Every pull request | Planned, once there is something to measure |
| A run on real hardware | Whatever QEMU hides | At milestones | Planned |

Nightly jobs run on the code host's own machines. Agents only look at what
fails.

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
interrupt hardware its ACPI tables describe.

There are thirty-seven scenarios: a good boot, kernel files that are
missing, empty, damaged or cannot be placed, a processor without
no-execute pages, a kernel that panics, a damaged hand-off structure, a
hand-off structure with damaged physical map fields, one whose map base
is moved to where nothing is mapped (the kernel's first read through it
faults), a good boot with 5 GiB, memory above 4 GiB, a good boot with two
processors and room for four, three with devices added to the machine (an
NVMe and a USB controller; a USB controller behind a bridge behind a
root port; a second host bridge with a root port and an NVMe controller
on the buses it roots), five where the kernel cannot read the ACPI
tables (no root pointer; one at 2 GiB, past the reach with 256 MiB and in
a block the map leaves out with 5 GiB; one in the legacy hole at 640 KiB;
a MADT with one bit flipped), a kernel that finds no usable range
large enough for its frame tracker's bitmap, and eleven deliberate
faults, all made on the kernel's own address table, two of them through
the map of physical memory, one at a lower-half address the firmware had
mapped and one into the kernel's first device mapping. Three run with 5 GiB,
`large-memory`, `acpi-root-in-hole` and the fault `fault-read-hole`; the
rest, among them `fault-run-map`, run with 256 MiB. Every scenario whose
kernel ends normally, and every fault scenario, expects its ACPI line, its
frame tracker's line, the line for its switch to its own address table,
the line for its first device mapping, its leak test's line and the
lines of its walk of the PCI buses, one per function QEMU's monitor
lists for the machine, with the frames the tables took held to the
tracker's counts. `docs/boot.md`, "How it is
tested", lists them with their lines, and `docs/kernel.md` describes the
fault scenarios and the ACPI tables. Without hardware acceleration a 256 MiB boot that reaches the kernel's end takes about 2 s
on the development machine and a 5 GiB one about 4 s; the code host's
machines have not been timed.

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
panicked, refused its entry state or the hand-off structure, found the
map of physical memory wrong, could not read the ACPI tables, could not
track its free memory, could not switch to its own address table or map
the local interrupt controller, failed its leak test, could not walk
the PCI buses, or reported a fault; 35 means the boot stage reported a failure. All come from the
`isa-debug-exit` device, so a failing scenario ends in seconds instead of
waiting for the time limit. All scenarios run even when one fails. Each
prints its name and time, and a passing one the lines it matched as the
boot printed them, so where an expected line has a range or a `?`, the
value seen is shown.

## The kernel file

Two steps of `cargo xtask check` look at the kernel file itself:

- `kernel file` runs the ELF reader and the placement rules on the lean
  kernel file on the boot disk, and checks that it loads the same pages as
  the full file kept next to the build (`docs/boot.md`, "The kernel file").
- `reproducible kernel file` builds the kernel again in a copy of the
  repository in the system's temporary folder, and fails unless the
  linker's file, the full file and the lean file are the same bytes as the
  ones built here. It takes a few seconds.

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
lint step ends with `-D warnings`.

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

The footprint snapshot exists; every other snapshot below is planned, and
each arrives with the feature it measures.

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
