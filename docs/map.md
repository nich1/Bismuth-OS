# Feature map

What exists, where it lives, and how to exercise it. Read this before
exploring the code. `cargo xtask check` fails if a path named here does not
exist, or if one of these is not named here: a `.rs` file under the `src`
folder of a top-level folder, any file under `tools`, `.github` or
`.githooks`, or a folder directly under `.claude` that holds files. It looks
only at the files the next commit would see: those git tracks that are
still on disk, and untracked ones that `.gitignore` does not exclude. Build
output and nested worktrees are left out. So update this file in the same
pull request that moves or adds something. The check does not see an
addition inside a file, such as a command or a feature, nor whether a row
describes it rightly.

## The system

| Part | Where | What it does | How to exercise it |
|---|---|---|---|
| Boot stage | `boot/src/main.rs` | The program the firmware loads. Prints one line on the serial port and one on the screen, reads the kernel file and checks it with the ELF reader, copies its segments into pages from the firmware, gives them their kernel addresses, a stack and a read-only window for the hand-off structure, reads the memory map and ends the firmware's boot services, builds the hand-off structure, prints each result on the serial port, then jumps to the kernel with the structure's address in `rdi`; on a failure it halts instead. Its `damage-handoff` feature, for the boot test only, damages the structure's marker | `cargo xtask test` |
| Leaving the firmware | `boot/src/leave.rs` | The order of the calls that read the memory map and end boot services (`GetMemoryMap`, a buffer with room to spare, the hand-off builder's working space, `ExitBootServices`, one retry on a stale key), over a trait the boot services implement, the reading of the map's descriptors (specific-purpose memory read as reserved), and the count of its entries and usable pages. No firmware code | `cargo xtask check` runs its unit tests through `xtask`, with stand-in calls for each failure; `cargo xtask test` checks the `FIRMWARE LEFT` line |
| Kernel copy | `boot/src/load.rs` | Copies each loadable segment of the kernel into cleared pages of its own and records, per segment, the physical and kernel address of its pages, their count and permissions; sums the copied pages | `cargo xtask test` checks the sum against one computed on the host |
| Building the hand-off | `boot/src/handoff.rs` | Builds the hand-off structure from the saved memory map once boot services have ended: every descriptor, then the kernel's segments, stack and table frames set aside as the kernel's, written into the hand-off window; and the working space that needs. No firmware code | `cargo xtask check` runs its unit tests through `xtask`; `cargo xtask test` checks the kernel's `MEMORY` line |
| Kernel addresses | `boot/src/map.rs` | Builds new address tables from a copy of the firmware's top-level table plus each kernel segment at its kernel address with its own permissions, the kernel's stack below them and the hand-off window below that, read-only, switches to them, then walks the tables in use, reads the kernel back through its kernel addresses, and checks the stack's pages, that its guard page is missing, and the window's pages | `cargo xtask test` checks the `PLACED` line against the file |
| Table memory | `boot/src/memory.rs` | The frames the new tables live in, taken from the firmware in one block, the read of the firmware's top-level table, the read-back at kernel addresses, and the hand-off builder's working space made from pages: the `unsafe` part of the table work | `cargo xtask test` |
| Processor registers | `boot/src/cpu.rs` | Reads CR0, CR3, CR4 and `IA32_EFER`; writes CR3 and `IA32_EFER`; asks `CPUID` whether pages can be marked no-execute; turns interrupts off; jumps to the kernel on its own stack with interrupts off and the hand-off address in `rdi` | `cargo xtask test` |
| Kernel file report | `boot/src/report.rs` | The lines the boot stage prints about the kernel file, its copy, its addresses, leaving the firmware and the hand-off, and the reason for each failure, built without allocation | `cargo xtask check` runs its unit tests through `xtask` |
| Serial output | `boot/src/serial.rs` | Sets up the first serial port and writes text to it | `cargo xtask test` reads what it prints |
| Firmware interface | `boot/src/uefi.rs` | The few UEFI structures the boot stage uses, and the firmware text console | `cargo xtask run` shows the console line |
| Boot services | `boot/src/uefi/boot_services.rs` | Memory and page allocation, protocol lookup, reading the memory map and ending boot services (taking the firmware console with them), through the firmware; in the test build, the boot services pointer read after the exit | `cargo xtask test` |
| Firmware file reading | `boot/src/uefi/file.rs` | Reads a whole file from the disk the boot stage was loaded from | `cargo xtask test` boots disks with a good, missing, empty and damaged kernel file |
| Port access | `boot/src/port.rs` | Reads and writes x86 I/O ports | Used by serial output |
| Kernel | `kernel/src/main.rs` | A separate program, built as an ELF file for the `x86_64-unknown-none` target. The boot stage reads, checks and copies its file, maps it at its address with a stack, and jumps to its entry point. The kernel checks the state it was entered in, loads its own descriptor tables and prints `BISMUTH KERNEL TABLES OK`, reads the hand-off structure and prints `BISMUTH KERNEL MEMORY regions=... usable=... kernel=...`, then `BISMUTH KERNEL OK` on the serial port and stops; a broken entry state prints `BISMUTH KERNEL ENTRY ERROR: ...`, an unusable hand-off `BISMUTH KERNEL HANDOFF ERROR: ...`, a fault `BISMUTH KERNEL FAULT ...` and its panic handler `BISMUTH KERNEL PANIC`. With `qemu-exit` it then exits QEMU (65, or 67 on any failure); `panic-at-entry` makes it panic once it has printed its `MEMORY` line, and each `fault-*` feature makes one deliberate fault after that line, for the boot test | `cargo xtask test` boots it; `cargo xtask check` reads its file |
| Processor instructions | `kernel/src/cpu.rs` | The entry stub, which records the stack pointer and flags as the boot stage left them and calls the kernel proper with them and the hand-off address; reads of CR0, CR2 and the segment and task registers, the write of CR0; and the halt loop | Used by the kernel |
| Hand-off window | `kernel/src/handoff.rs` | Makes the hand-off window the boot stage mapped into bytes for the reader: the kernel's one `unsafe` step in reading the structure | `cargo xtask test` |
| Processor takeover | `kernel/src/takeover.rs` | Owns the kernel's segment table, task state segment, interrupt table and the three emergency stacks (double fault, non-maskable interrupt, machine check) as statics written once; builds them with `bismuth-descriptors`, loads them in order, reads the selectors back and turns on `CR0.WP` (`docs/kernel.md`) | `cargo xtask test`: every kernel scenario expects its line |
| Table loading | `kernel/src/load.rs` | `lgdt`, the far return that reloads CS, the data segment registers, `ltr` and `lidt`, each taking what the library built | `cargo xtask test`; the fault scenarios show the tables in use |
| Entry stubs | `kernel/src/vectors.rs` | One assembly stub per vector, 0 to 255, assembled from the exception table's error-code mask, that makes the stack one frame and calls the handler, which prints the fault line and stops | `cargo xtask test` runs the fault scenarios |
| Fault report | `kernel/src/fault.rs` | The frame the stubs build, the error-code mask from the library's exception table, each vector's name and the `BISMUTH KERNEL FAULT` line. No hardware code | `cargo xtask check` runs its unit tests through `xtask` |
| Deliberate faults | `kernel/src/deliberate.rs` | With a `fault-*` feature, the one fault the boot test asks for: divide by zero, `ud2`, a write to a read-only page, a call into data, a read of the guard page, a stack overflow, or `int 255` | `cargo xtask test` builds one kernel file per fault |
| Entry checks | `kernel/src/entry.rs` | Checks the recorded entry state against the contract in `docs/boot.md`: interrupts off, direction flag clear, stack pointer aligned for a function entry and in the top half, and the hand-off address the contract's window; counts the hand-off structure's regions, usable pages and kernel pages; writes decimal numbers. No hardware code | `cargo xtask check` runs its unit tests through `xtask`; `cargo xtask test` boots it |
| Kernel port access | `kernel/src/port.rs` | Reads and writes x86 I/O ports, and with `qemu-exit` makes QEMU exit | Used by the kernel's serial output |
| Kernel serial output | `kernel/src/serial.rs` | Sets up the first serial port again and writes text to it | `cargo xtask test` reads what it prints |
| ELF reader | `elf/src/lib.rs` | Safe, allocation-free library that checks an ELF file and reports its entry point and loadable segments, or an error. The boot stage uses it on the kernel file | `cargo xtask check` runs its unit tests (`elf/src/tests.rs`) and runs it on the kernel file |
| Placement rules | `elf/src/place.rs` | Part of the ELF reader. The one copy of the rules for placing the kernel at the addresses it is linked for (fixed-address executable, at or above `0xFFFF_FFFF_8000_0000`, no shared pages, at most 16384 pages and 8 segments, not on the last page of the address range, entry point in an executable segment), the pages each segment takes, the FNV-1a checksum, where the kernel's stack and its guard page go (just below the lowest address a segment may use), where the hand-off window goes (below the guard page), and the number of table frames the boot stage takes. Used by the boot stage and by `cargo xtask check` | `cargo xtask check` runs its unit tests (`elf/src/place/tests.rs`) |
| Frame tracker | `frames/src/lib.rs` | Safe, allocation-free library that keeps track of which 4 KiB frames of a range of physical memory are free, in a bitmap the caller lends it: adds usable ranges, reserves taken ones, hands out the lowest free frame and takes it back, refuses bad calls with an error, and keeps exact counts with a recount to check them against. Not used by the boot stage or the kernel yet | `cargo xtask check` runs its unit tests (`frames/src/tests.rs`) |
| Address table builder | `paging/src/lib.rs` | Safe, allocation-free library that builds x86-64 4-level address tables (page tables): maps a range of virtual addresses to physical ones with 4 KiB pages and read, write and execute permissions, in memory the caller lends it, and looks an address up the way the processor does. The boot stage uses it to put the kernel at its address and to check the result | `cargo xtask check` runs its unit tests (`paging/src/tests.rs`) |
| Hand-off structure | `handoff/src/lib.rs` | Safe, allocation-free library for the structure the boot stage will hand the kernel: Bismuth's own memory map, with each firmware memory type turned into one of Bismuth's kinds. The builder takes firmware descriptors in any order, sets ranges aside for the kernel and writes the sorted, merged list; the reader checks any bytes and lists the regions and the usable pages. The boot stage writes the structure with it and the kernel reads it | `cargo xtask check` runs its unit tests (`handoff/src/tests.rs`) |
| ACPI reader | `acpi/src/lib.rs` | Safe, allocation-free library that checks ACPI tables in bytes the caller has read: the root pointer (both revisions, and which table of tables to use), any table's header and checksum, the RSDT and XSDT and the addresses they list, and the interrupt controller table (MADT) with its processor, I/O APIC, interrupt override, NMI, address override and x2APIC entries, other entry types passed through as unknown. Never reads memory itself. Nothing uses it yet | `cargo xtask check` runs its unit tests (`acpi/src/tests.rs`), among them one on the tables QEMU generates (`acpi/tests/data/qemu-q35.bin`, captured as `acpi/tests/data/qemu-q35.md` says) |
| Interrupt controllers | `apic/src/lib.rs` | Safe, allocation-free library with no hardware access that encodes and decodes the interrupt controller registers: the local APIC's register offsets (xAPIC), its spurious-interrupt vector register, its timer, LINT0, LINT1 and error entries (with the LINT entry for the NMI an ACPI local APIC NMI entry describes), the timer divide configuration, the interrupt command register for a fixed interrupt, INIT and start-up, and the version register; the I/O APIC's access registers, register indices, version register and redirection entries (with the entry for an ISA line and its ACPI flags, and a masked default); and the port writes that initialise the two legacy 8259A controllers at a vector base and mask them. Refuses bad values with an error. Nothing uses it yet | `cargo xtask check` runs its unit tests (`apic/src/tests.rs`) |
| Descriptor tables | `descriptors/src/lib.rs` | Safe, allocation-free library with no hardware access that encodes and decodes the x86-64 descriptor table entries: segment selectors, the segment table (GDT) entries in the order the kernel will use (null, kernel code, kernel data, user data, user code, then the TSS descriptor), the 64-bit task state segment as 104 bytes with accessors, interrupt and trap gates, the 10-byte operand of `lgdt` and `lidt`, and the table of exceptions 0 to 31 with their error codes and classes. Refuses bad values with an error. The kernel builds its tables with it | `cargo xtask check` runs its unit tests (`descriptors/src/tests.rs`) |
| PCI configuration reader | `pci/src/lib.rs` | Safe, allocation-free library that reads PCI configuration data in bytes the caller has read: the ACPI table `MCFG` (on top of the ACPI reader's table check) and the physical address of a function's configuration space from an allocation, bus, device and function; the configuration header (IDs, command and status with named bits, class, header type 0 or 1 and their fields, a vendor of 0xFFFF read as no function); the address registers, decoded, paired for 64 bits and sized from their read-back; and the capability list, checked up front, with MSI, MSI-X and PCI Express decoded and other IDs passed through. Never reads memory or ports itself. Nothing uses it yet | `cargo xtask check` runs its unit tests (`pci/src/tests.rs`), among them one on the configuration data of QEMU's devices (`pci/tests/data/qemu-q35.bin`, captured as `pci/tests/data/qemu-q35.md` says) |
| NVMe structures | `nvme/src/lib.rs` | Safe, allocation-free library with no hardware access for the values an NVMe driver reads and writes (NVM Express Base Specification 1.4): the controller's register offsets and doorbell offsets, CAP, VS and CSTS read, CC and AQA encoded and decoded (with the usual configuration for a page size CAP allows); the 64-byte submission entry with accessors and the 16-byte completion entry reader with its status; the admin commands Identify (controller, namespace, active namespace list), Create and Delete I/O Completion and Submission Queue and Set Features for Number of Queues (with the grant read from the completion), and Read and Write, each encoded and decoded; and readers of the Identify Controller, Identify Namespace and active namespace list data in a 4096-byte buffer. PRP data pointers only. Refuses bad values with an error. Nothing uses it yet | `cargo xtask check` runs its unit tests (`nvme/src/tests.rs`), among them one on the registers of QEMU's controller (`nvme/tests/data/qemu-registers.bin`, captured as `nvme/tests/data/qemu-registers.md` says) |
| GPT reader | `gpt/src/lib.rs` | Safe, allocation-free library with no hardware access that reads a GUID Partition Table (UEFI 2.10, chapter 5) from blocks the caller has read, for 512- and 4096-byte blocks: block 0 told apart as a protective MBR, a hybrid one, an old-style MBR, a blank block or none of these; the header checked (marker, revision, size, CRC-32, that it is where it says, the other copy, the usable range and the entry array all on the disk and apart); the entry array checked (CRC-32, every used entry in the usable range, ending after it starts, no two sharing a block) and its used entries listed with type, identifier, blocks, attributes and name; GUIDs in their mixed byte order and text form. A reader says which blocks it wants next, reads both copies with one buffer and says which copy it used and what was wrong with the other. Does no input or output itself; does not write or repair a table. Nothing uses it yet | `cargo xtask check` runs its unit tests (`gpt/src/tests.rs`), among them two on tables util-linux `sfdisk` made (`gpt/tests/data/sfdisk-512.bin` and `gpt/tests/data/sfdisk-4096.bin`, made as `gpt/tests/data/sfdisk.md` says) |

## The boot disk

`cargo xtask build` lays it out in the target/esp folder. These paths are
written without code marks because they exist only after a build:

| File | What it is |
|---|---|
| EFI/BOOT/BOOTX64.EFI | The boot stage, which the firmware runs |
| EFI/BISMUTH/KERNEL.ELF | The kernel, the lean file: without debug information or symbols. The boot stage reads, checks and copies it into memory, maps it at its address and starts it |

Next to the build, in target/x86_64-unknown-none/debug, bismuth-kernel is
the file the linker made, bismuth-kernel.full the same with its sections
laid out after the loaded contents, for a debugger, and
bismuth-kernel.lean the copy that goes on the disks. The full and lean
files load the same pages (`docs/boot.md`, "The kernel file").

`cargo xtask test` also lays out one disk per boot scenario under
target/boot-scenarios, each with the boot stage and its own kernel file, or
none. One of those kernel files is built to panic on entry, seven more
each to make one deliberate fault, and one disk gets a boot stage built
to damage the hand-off structure (kept in target/boot-damaged).

## Building and checking

| Part | Where | What it does |
|---|---|---|
| Build runner | `xtask/src/main.rs` | `build`, `run`, `test`, `snapshot` and `check`, and dispatches the code host commands, `issue-list` among them. Its usage text is the list of commands. `test` runs the boot scenarios. Builds the kernel so that the folder leaves no trace in it, and writes its full and lean files. `check` also runs the ELF reader and the placement rules on the kernel file, checks the full and lean files load the same pages, and builds the kernel in a copy of the repository to check it gets the same bytes |
| Command table check | `xtask/src/command_tables.rs` | Unit tests that fail when the command tables in `AGENTS.md` and `README.md` differ from the commands in the usage text or from each other in any word, when another document has a command table these tests do not read, when the usage text differs from the commands `main()` accepts, or when a usage line is indented so that it would not be read as a command or a description |
| Check step tests | `xtask/src/check_tests.rs` | Unit tests that fail when `check` loses a step: a workspace package's unit tests or lints, `--all-targets` on a host package's lints, `-D warnings` on any, or one of its own steps. Also test that a step that panics or fails with several lines ends with a verdict, how `BISMUTH_REQUIRE_QEMU` is read, and that a passing boot scenario prints the lines the boot printed |
| Map rule | `xtask/src/map_rows.rs` | Which files the feature map must name, for the `map` step of `check` |
| Skill shape check | `xtask/src/skills.rs` | Unit tests that fail when a skill in `.claude/skills/` loses its front matter, a numbered step its check, or its table of what to do when a step fails |
| Code host commands | `xtask/src/host.rs` | `pr-open`, `pr-edit`, `pr-ready`, `pr-wait`, `issue-list`, `issue-read`, `issue-comment` and `issue-new`, through `gh`. Checks every title and body with the rule in `tools/check-attribution.sh` before sending it |
| Footprint snapshot | `xtask/src/footprint.rs` | Measures boot image size, the lean kernel file's size and loaded pages, `unsafe` counts per file and per kind (blocks, `unsafe fn` declarations, `#[unsafe(...)]` attributes, `unsafe extern` blocks, `unsafe impl`s) of the boot stage, the kernel and the libraries, and third-party packages, and compares the report with the stored one |
| Stored footprint | `snapshots/footprint.txt` | The expected footprint report. `cargo xtask snapshot --update` rewrites it |
| Kernel build settings | `.cargo/config.toml` | Builds the kernel as a fixed-address executable at `0xFFFF_FFFF_8000_0000`, and defines the `cargo xtask` alias |
| Pinned compiler | `rust-toolchain.toml` | The Rust version and the build targets for the boot stage (UEFI) and the kernel |
| Boot checks | `.github/workflows/ci.yml` | Runs `cargo xtask check` on every pull request and on `main`, but not when only a title or description is edited |
| Text checks | `.github/workflows/text.yml` | Runs the authorship, naming and workflow checks below on every pull request and on `main`, and again when a title or description is edited |
| Credit check | `tools/check-attribution.sh` | Fails text that credits a tool |
| Authorship check | `tools/check-history.sh` | Fails commits or pull requests that are not the owner's |
| Naming check | `tools/check-names.sh` | Fails branch names, commit subjects and titles that do not follow the convention |
| Workflow check | `tools/check-workflows.sh` | Fails a workflow that runs the boot test and also re-runs on title or description edits, or does not set `BISMUTH_REQUIRE_QEMU: 1` (which makes a missing QEMU a failure) on the step that runs it, its job or the workflow |
| Workflow check tests | `tools/test-check-workflows.sh` | Runs the workflow check on sample workflow files and on the real ones, and fails on a wrong verdict. The text checks run it |
| Commit hook | `.githooks/commit-msg` | Runs the credit and naming checks before a commit is made |

## Documents

| Document | What it covers |
|---|---|
| `docs/decisions.md` | What has been decided, and why |
| `docs/boot.md` | How the system starts |
| `docs/kernel.md` | How the kernel takes over the processor: its segment table, task state segment and interrupt table, what happens on a fault, and the fault scenarios |
| `docs/handoff.md` | The structure the boot stage hands the kernel: its layout, the kinds of memory, and the firmware type to kind table |
| `docs/testing.md` | How it is tested, the footprint snapshot, and the planned snapshots |
| `docs/workflow.md` | Who does what, and the path of a task |
| `AGENTS.md` | The rules every contributor follows |

## Agent roles and procedures

| Part | Where |
|---|---|
| Role definitions | `.claude/agents/` |
| Procedures | `.claude/skills/` |
| Pull request template | `.github/pull_request_template.md` |
