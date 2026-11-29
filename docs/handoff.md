# The hand-off structure

This explains what the boot stage tells the kernel when it starts it, how
that is laid out in memory, and why it is laid out this way. The code is
the `handoff` library (`bismuth-handoff`). The boot stage fills it in
(`boot/src/handoff.rs`) and the kernel reads it (`kernel/src/main.rs`);
"How the boot stage fills it in" and "How the kernel reads it" below say
how.

## What it is and why the kernel gets its own format

When the kernel starts, the firmware has gone. The kernel cannot ask it
anything, so whatever it needs to know about the machine has to be written
down for it beforehand. The most important thing is the *memory map*: which
ranges of physical memory exist and what each may be used for. Without it
the kernel cannot tell free memory from memory the firmware still needs, or
from a device's registers.

The firmware has a memory map of its own, but in the firmware's terms: a
list of *descriptors*, each a type number, a start address and a number of
4 KiB pages, with types such as "boot services data" that only make sense
while the firmware runs. The boot stage turns that into a list in Bismuth's
own terms, adds what only it knows (which pages it put the kernel in), and
hands the kernel that. The kernel then depends on nothing about how it was
loaded except this one structure, which is what `docs/decisions.md` asks
for: a different boot stage would only have to write the same structure.

## The layout

The structure is a run of bytes. Every field is at a fixed offset and is
stored little-endian (lowest byte first, as x86-64 stores numbers), so the
boot stage and the kernel agree on it byte for byte. That is a choice: Rust
lays out an ordinary type however the compiler likes, and the boot stage
and the kernel are built for different targets, so the library does not
rely on any type's layout. It writes and reads each field at its offset
with safe code, the way the ELF reader reads a file, and checks every
offset against the length of the bytes first.

**The header,** 104 bytes in version 1.3, which the boot stage writes;
version 1.2 had the first 48, version 1.1 the first 40 and version 1.0 the
first 24:

| Offset | Size | Field |
|---|---|---|
| 0 | 8 | Marker: the ASCII bytes `BISMHAND` |
| 8 | 2 | Major version: 1 |
| 10 | 2 | Minor version: 3 (2 for version 1.2, 1 for 1.1, 0 for 1.0) |
| 12 | 4 | Total length of the structure in bytes, header included |
| 16 | 4 | Header size in bytes: where the region list starts (104; 48 in version 1.2, 40 in 1.1, 24 in 1.0) |
| 20 | 4 | Number of regions |
| 24 | 8 | Since 1.1: the physical map's base, the virtual address at which physical address 0 appears |
| 32 | 8 | Since 1.1: the physical map's reach, how many bytes of physical addresses from 0 it covers |
| 40 | 8 | Since 1.2: the physical address of the firmware's ACPI root pointer, or 0 if it gave none |
| 48 | 8 | Since 1.3: the physical address of the display's frame buffer, or 0 if there is none |
| 56 | 8 | Since 1.3: the frame buffer's size in bytes, or 0 if there is none |
| 64 | 36 | Since 1.3: the display mode's information, the firmware's 36 bytes as it gave them, or zeros |
| 100 | 4 | Written as zero, not read |

**The display's fields.** The firmware draws on the screen through its
Graphics Output Protocol (UEFI 2.10, section 12.9), whose current mode
says how many pixels there are, how a pixel holds a colour, how far apart
the lines are, and where the frame buffer is: the memory that holds the
pixels. The boot stage reads the mode while boot services run, does not
change it, and copies three things here (`docs/boot.md`, "The display"):
the frame buffer's address (`FrameBufferBase`) and size
(`FrameBufferSize`), and the mode's information
(`EFI_GRAPHICS_OUTPUT_MODE_INFORMATION`: nine 32-bit little-endian
fields, version, width, height, pixel format, the red, green, blue and
reserved masks, and pixels per line), byte for byte. The firmware may
state a longer information structure; only its first 36 bytes, the ones
UEFI 2.10 defines, are copied. Nothing is checked here: what the kernel
can draw into is the kernel's to decide (`docs/kernel.md`, "The
screen"). An address and a size both zero mean there is no display, and
the reader reports none; the boot stage writes zeros when the firmware has
no such protocol, gives no mode information, or the mode has no frame
buffer. The firmware's own copy of the mode lives in boot-services memory,
which is why the bytes are copied rather than pointed to.

**The ACPI root pointer's field.** The ACPI root pointer (the RSDP) is
the firmware's way in to the ACPI tables, which describe the machine: its
processors and interrupt controllers among much else. The boot stage
takes its address from the firmware's configuration table (`docs/boot.md`)
and writes it as it is: it need not be aligned (QEMU's ends in `014`),
and nothing at it is checked. Zero means the firmware gave none; the boot
stage does not stop for that, and the reader reports it as none, as it
does for a structure older than 1.2. What the kernel may read there is
the kernel's to decide (`docs/kernel.md`, "The ACPI tables").

**The physical map's fields.** The kernel reaches physical address `p`
below the reach at base + `p` (`docs/boot.md`, "The map of physical
memory"). The base must be in the top half of the address range
(0xFFFF_8000_0000_0000 or above) and a multiple of 2 MiB; the reach must
be a non-zero multiple of 2 MiB; and base + reach must stay below 2^64,
so the whole map lies in the top half. Every region of a kind the map
covers (below) must end at or below the reach; a device's, persistent
memory and reserved memory may lie anywhere. A 2 MiB block below the reach
that no covered region touches is not mapped: the reach says how far
addresses are in range, not that every one of them holds memory.

**The region list** follows, one 24-byte entry per region, sorted by
address, no two overlapping:

| Offset in the entry | Size | Field |
|---|---|---|
| 0 | 8 | Physical start address, a multiple of 4096 |
| 8 | 8 | Length in 4 KiB pages, at least 1 |
| 16 | 4 | Kind, as a number (see below) |
| 20 | 4 | Written as zero, not read |

The last four bytes keep each entry a multiple of 8 bytes long.

**Versions.** A reader accepts only major version 1, and any minor version.
A minor version may only add what an older reader can skip without harm: a
longer header (the header size says where the regions start), fields after
the region list (the total length covers them), a meaning for an entry's
last four bytes, or new kind numbers, which an older reader treats as
reserved and so never uses. Anything else, such as moving a field, needs a
new major version, which an older reader refuses.

Version 1.1 added the physical map's two fields by lengthening the header,
so a 1.0 reader skips them. A 1.1 reader reads a 1.0 structure as one with
no physical map, and the kernel refuses that, since it needs the map. A
structure of minor version 1 or more must have a header of at least 40
bytes, since every later minor version keeps 1.1's fields.

Version 1.2 added the ACPI root pointer's field the same way, after
1.1's, so a 1.1 reader, which reads the map at 24 and 32 and the regions
from the stated header size, skips it: a 1.2 structure keeps every rule a
1.1 reader checks. A 1.2 reader reads a 1.1 or 1.0 structure as one with
no root pointer. The kernel still needs only 1.1 to start; without a root
pointer, from an older structure or a zero field alike, it stops with its
ACPI error line (`docs/kernel.md`). A structure of minor version 2 or
more must have a header of at least 48 bytes, since every later minor
version keeps 1.2's field.

Version 1.3 added the display's fields the same way, after 1.2's, so a
1.2 reader, which reads the root pointer at 40 and the regions from the
stated header size, skips them, and a 1.3 structure keeps every rule a
1.2 reader checks. A 1.3 reader reads a 1.2 or older structure as one with
no display. The kernel still needs only 1.1 to start, and 1.2 for its
ACPI reading: without a display, from an older structure or zero fields
alike, it prints on the serial port only and says so (`docs/kernel.md`,
"The screen"). A structure of minor version 3 or more must have a header
of at least 104 bytes, since every later minor version keeps 1.3's fields.

## The kinds of memory

| Number | Kind | What it means for the kernel |
|---|---|---|
| 1 | Usable | Free. The kernel may use it at once. |
| 2 | Kernel | The kernel's own: its segments, its stack and the frames of the address tables it starts on. Keep. |
| 3 | Boot services | Lent by the firmware for its boot services. Free once the kernel runs on address tables of its own: the first tables' lower levels are copies of the firmware's pointers into this memory. |
| 4 | Loader | The boot stage's own memory that is not the kernel's: its code, its data, the kernel file it read, and this structure. Free once the kernel runs on its own tables and has finished reading the structure. |
| 5 | Firmware runtime | The firmware's runtime services, which keep running after the boot stage leaves. Never touch. |
| 6 | ACPI reclaimable | Holds ACPI tables, which describe the machine. Free once the kernel has read them. |
| 7 | ACPI preserved | Firmware memory that must survive sleep states. Never touch. |
| 8 | Device | Registers of a device, reached at memory addresses. Not memory. |
| 9 | Persistent | Memory that keeps its contents without power. Not for general use. |
| 10 | Reserved | Unusable, reserved, or of a type Bismuth does not know. Never touch. |

Any other number is read as reserved. Number 0 is not used, so an entry
left as zeros is never mistaken for free memory.

**What the physical map covers.** Kinds 1 to 7 are covered by the map:
the boot stage maps every 2 MiB block that holds any of them, writable;
kinds 8 (device), 9 (persistent) and 10 (reserved) are left out. Covered
is not the same as the kernel's to change: firmware runtime (5) and ACPI
preserved (7) memory are covered but must never be touched, and neither
must the bytes of a left-out region that share a 2 MiB block with
covered memory, which the map also reaches, writable.
Device registers get mappings of their own from the drivers that need
them; persistent memory is a storage-like device that will get its own;
reserved memory, which also stands for unusable memory, processor
firmware, memory not yet accepted and unknown types, is not to be
touched. `Kind::in_physical_map` is this rule, and both the boot stage,
when it builds the map, and the builder and the reader, when they hold
the regions to the reach, use it.

The kernel's own memory is one kind rather than one each for segments,
stack and tables. The kernel can tell which frame is which by walking the
address tables it was started on, so separate kinds would only repeat that
and could disagree with it. If the kernel later needs them told apart, a
minor version can add kinds.

## From firmware types to kinds

The types come from the UEFI specification, version 2.10, section 7.2
"Memory Allocation Services": the `EFI_MEMORY_TYPE` list under
`AllocatePages()`, and the tables of how each type may be used before and
after `ExitBootServices()`. Every type number maps to exactly one kind, and
only conventional memory becomes usable.

| Type | Number | Kind | Why |
|---|---|---|---|
| `EfiReservedMemoryType` | 0 | Reserved | Not to be used |
| `EfiLoaderCode` | 1 | Loader | What the boot stage allocated |
| `EfiLoaderData` | 2 | Loader | What the boot stage allocated, including every page it puts the kernel in |
| `EfiBootServicesCode` | 3 | Boot services | The firmware's until the kernel leaves the tables that point here |
| `EfiBootServicesData` | 4 | Boot services | The same |
| `EfiRuntimeServicesCode` | 5 | Firmware runtime | The firmware keeps using it |
| `EfiRuntimeServicesData` | 6 | Firmware runtime | The same |
| `EfiConventionalMemory` | 7 | Usable | Free |
| `EfiUnusableMemory` | 8 | Reserved | The firmware found errors in it |
| `EfiACPIReclaimMemory` | 9 | ACPI reclaimable | ACPI tables, free once read |
| `EfiACPIMemoryNVS` | 10 | ACPI preserved | The firmware needs it kept across sleep |
| `EfiMemoryMappedIO` | 11 | Device | Device registers, not memory |
| `EfiMemoryMappedIOPortSpace` | 12 | Device | The same |
| `EfiPalCode` | 13 | Reserved | Processor firmware (on Itanium), to be kept |
| `EfiPersistentMemory` | 14 | Persistent | Keeps its contents, so not scratch memory |
| `EfiUnacceptedMemoryType` | 15 | Reserved | Faults until accepted, which Bismuth does not do |
| `EfiMaxMemoryType` and up | 16 to 0x6FFFFFFF | Reserved | Not valid types |
| Reserved for the machine's maker | 0x70000000 to 0x7FFFFFFF | Reserved | Meaning unknown to Bismuth |
| Reserved for operating system loaders | 0x80000000 to 0xFFFFFFFF | Reserved | Bismuth's boot stage uses none, so they are someone else's |

## Building it

The boot stage uses the `Builder`. It lends the builder space for a fixed
number of regions, adds the firmware's descriptors one at a time in any
order, then sets aside each range it used for the kernel, and finally has
the structure written into bytes it also provides. The builder never
allocates and never panics; every refusal leaves the map as it was.

- A descriptor with no pages describes nothing and is skipped.
- A start that is not a multiple of 4096, a range whose end does not fit in
  64 bits or passes 2^52 (the most physical memory x86-64 can address), and
  a descriptor that overlaps one already added are refused.
- A range set aside for the kernel must have at least one page and lie
  wholly in memory the firmware lists as the boot stage's (`EfiLoaderCode`
  or `EfiLoaderData`) and not already set aside. It may cover part of one
  region or several neighbouring ones. Memory the firmware lists as free is
  refused too: the boot stage gets every page it gives the kernel from the
  firmware, as loader data, so a free page there would mean a mistake.
- Running out of the lent space, and bytes too few for the structure, are
  refused.
- The physical map is given with `set_physical_map`, which refuses fields
  that break the rules above. With a map the builder writes version 1.3,
  and refuses to write a region of a covered kind that ends past the
  reach; without one it writes version 1.0.
- The ACPI root pointer's address is given with `set_acpi_root`, after
  the map: it is refused without one, since version 1.0 has no place for
  it. It is written as given; without it, or with zero, the field is
  zero.
- The display is given with `set_display`, after the map, refused without
  one for the same reason. It is written as given; without it, or with
  `None`, its fields are zeros. Bytes 100 to 103 are written as zero.

When writing, the builder sorts the regions by address and merges
neighbours of the same kind, so the list is as short as it can be.

## Reading it

The kernel uses `Handoff::read`. It treats the bytes as untrusted: any
bytes give either an error or a view whose regions all lie inside them. It
checks the marker, the major version, that the total length fits the
bytes, that the header size is at least 24 and fits the length, that the
regions fit the length, and that each region starts on a page, has at least
one page, ends at or below 2^52 and starts at or after the end of the one
before. From minor version 1 on it also checks that the header is at least
40 bytes, that the physical map's fields keep their rules, and that every
region of a covered kind ends at or below the reach; from minor version 2
on, that the header is at least 48 bytes; from minor version 3 on, that
it is at least 104. Then it offers the regions in order, the total number
of usable pages, the physical map, if there is one, the ACPI root
pointer's address, if there is one and it is not zero, and the display,
if there is one and its address and size are not both zero.

## How the boot stage fills it in

Allocating changes the firmware's memory map, so everything the
structure needs is allocated before the map is read for the last time,
and the structure is written after boot services have ended, from that
map (`docs/boot.md`, "Leaving the firmware"):

- **The window,** 8 pages of loader data allocated with the kernel's
  stack, mapped read-only and not executable at `0xFFFF_FFFF_7FFE_0000`
  in the kernel's tables (`HANDOFF_ADDRESS` and `HANDOFF_PAGES` in
  `elf/src/place.rs`). 32 KiB holds 1364 regions; a map that needs more
  stops the boot with `BISMUTH HANDOFF ERROR: the structure needs ...
  bytes, more than the window's 32768`.
- **The builder's working space,** whole pages of loader data allocated
  between the map's buffer and the final read, with one region for each
  descriptor the map's buffer could hold and two for each range set aside
  for the kernel.

Then every descriptor of the map goes to `add_firmware`, stepping by the
entry size the firmware states. A descriptor whose attributes carry
`EFI_MEMORY_SP` (UEFI 2.10, section 7.2, "Memory Attribute
Definitions"), memory set aside for a specific purpose, goes in as
`EfiReservedMemoryType` whatever its type, since the builder sees only
the type and such memory is not for general use. Then each range that is
now the kernel's goes to `set_aside_for_kernel`, the physical map's base
and reach go to `set_physical_map`, the ACPI root pointer's address, read
from the configuration table before boot services ended, goes to
`set_acpi_root`, the display, read just before boot services ended, goes
to `set_display`, and the structure is written into the window. The
reach comes from the memory map as it was read before boot
services ended; the final map's covered memory must lie inside it, which
the builder checks. Every refusal stops the boot with a line starting
`BISMUTH HANDOFF ERROR:`.

**What counts as the kernel's own:** each loaded segment's pages, the
stack's 16 pages and the whole block of table frames set aside, used or
not: 54 for the kernel's addresses and as many as the first reading of the
memory map called for the physical map, which is more than the map took if
the second reading needs fewer (`docs/boot.md`, "The map of physical
memory").
The kernel runs from all of them, and the tables in use are made of the
last. All are loader data, so all lie in loader memory, as the builder
requires. **What stays loader memory:** the boot stage's own code and
data, the kernel file it read, the memory map's buffer, the builder's
working space and the window itself: the kernel may reuse them once it
runs on tables of its own and has copied out what it needs from the
structure.

## How the kernel reads it

The boot stage passes the window's address in `rdi`, and the kernel's
entry receives it as its first argument. After its entry checks the
kernel checks the address (in the top half, on a page, and the window's
address), takes exactly the window's 32 KiB as bytes, and calls
`Handoff::read`. It prints `BISMUTH KERNEL MEMORY regions=<n>
usable=<pages> kernel=<pages>`: the regions, the reader's usable pages and
the sum of the regions of the kernel's kind. A refusal prints `BISMUTH
KERNEL HANDOFF ERROR:` and the reason, and stops with the kernel's
failure code; so does a structure of version 1.0 (`version 1.0 has no
physical map`). Damaged map fields read `the physical map's fields are
bad`, and a covered region past the reach `a region reaches past the
physical map`. The kernel's `physical` module then takes the map's base
and reach as the only way to turn a physical address into one it can use
(`docs/kernel.md`). Once it has proved the map, the kernel reads the ACPI
tables from the root pointer's address; with none it prints `BISMUTH
KERNEL ACPI ERROR: the hand-off gives no root pointer` and stops. Once
its leak test is done it reads the display: with none it prints `BISMUTH
KERNEL SCREEN none: the hand-off gives no display` and carries on with
the serial port only (`docs/kernel.md`, "The screen").

The kernel may use the usable regions at once and keeps its own. Until it
runs on tables of its own it must not reuse boot-services memory: the
lower-half tables of the address tables it starts on are the firmware's,
in boot-services data, and so are the firmware's interrupt table and, in
boot-services code, the handlers it points to. The kernel loads descriptor
tables of its own first thing (`docs/kernel.md`, "How the tables are
loaded"), and once its frame tracker is set up it switches to a top-level
address table of its own, which keeps only the boot stage's entries 256
and 511 (`docs/kernel.md`, "The kernel's own address tables"). From then
on nothing references the firmware's lower-half tables or its interrupt
table any more, but that memory is not reclaimed yet, and a device the
firmware left able to reach memory may still be using it
(`docs/kernel.md`, "What the firmware leaves, and what the reset
leaves"). The reader borrows the window's bytes, which are loader
memory, so the kernel copies the regions out (into its frame tracker's
block) before it could reuse loader memory. The kernel does allocate,
from usable memory only: the tracker's block, the frames of its own
tables (its top-level table and those of the device area), and the
frames its leak test takes and frees.

## How it is tested

`cargo xtask check` runs the library's unit tests (`handoff/src/tests.rs`).
The structures the reader is tested on are written byte by byte from the
tables above, not by the builder, so the two cannot share a mistake.

1. **One test per firmware type,** including both ends of each range of
   unassigned and set-aside numbers, and a test that no type other than 7
   is usable.
2. **Builder tests** for setting aside from the middle, the start and the
   end of a region and across several, merging, unsorted and overlapping
   input, every refusal, space that is exactly full and one short, and
   that the last four bytes of each entry are written as zero over bytes
   that were not.
3. **A randomised test** builds 20,000 random maps, compares the result of
   every step with a simple model (a table from page number to kind,
   including the error the model expects), then reads the written
   structure back and compares it with the model page by page.
4. **Reader tests** for each refusal, and a **corruption test** that
   damages a valid structure 50,000 times (random bytes, fields set to
   values at the edges, truncation) and checks that the reader never
   panics and never reports a region outside the bytes or out of order;
   it runs on a version 1.0 structure, on a version 1.1 one, whose map
   fields are among the targets, and an accepted map must keep its rules
   with every covered region inside its reach, and on a version 1.2 one,
   whose root pointer field is among them too, and an accepted root
   pointer must come from minor version 2 or later and not be zero.
5. **The physical map's fields:** written byte by byte for each rule the
   reader and the builder enforce, the edges that pass, the 1.1 header
   that must hold them, covered kinds past the reach refused and the
   others accepted, and one test per kind for `Kind::in_physical_map`,
   with one over every firmware type number that only 1 to 7, 9 and 10
   are covered.
6. **The ACPI root pointer's field:** read from version 1.2 and later,
   unaligned and any value passed on as it is, zero read as none; none
   from 1.1 or 1.0, even with a longer header that has bytes at 40; the
   1.2 header that must hold it, and 1.1's map rules still in force; the
   builder's 1.2 layout with and without a root pointer, and its refusal
   of one without a map. A 1.2 structure the builder wrote, with its minor
   version set to 1, stands for a 1.1 reader: it is accepted with the
   same map and regions and no root pointer. The kernel's need for a root
   pointer is tested with its ACPI reading (`kernel/src/acpi.rs`): a 1.1
   structure and a zero field both give the error for none.
7. **The display's fields:** read from version 1.3 and later, each of the
   mode's 36 bytes passed on from its offset, any address and size passed
   on unchecked, an address or a size of zero alone included, both zero
   read as none, and the header's last four bytes not read; none from 1.2
   and older, even with a header long enough to hold the fields; the 1.3
   header that must hold them, with 1.1's map rules still in force; the
   builder's 1.3 layout with and without a display, over bytes that were
   not zero, and its refusal of one without a map. A 1.3 structure the
   builder wrote, with its minor version set to 2, is read by this
   reader as a 1.2 structure: the same map, root pointer and regions, and
   no display. That test runs this reader, not an older one; a review
   built the 1.2, 1.1 and 1.0 readers themselves and found that each
   reads a 1.3 structure correctly, which no test here repeats. A
   corruption test on a 1.3 structure, with the display's fields among
   the targets, checks that an accepted display comes from minor version 3
   or later, as written, and never with both address and size zero.

The boot stage's use of it is tested on the development machine through
`xtask` (`boot/src/handoff.rs`: setting the kernel's ranges aside,
specific-purpose memory, the working space exactly enough and one short,
each refusal, the stated stride, the physical map written and held to the
memory, the root pointer written as given, the two ACPI GUIDs in their
memory byte order and the 2.0 entry chosen before the 1.0 one, the
display written as given; `boot/src/display.rs`: what is recorded of the
firmware's mode), and in
QEMU by `cargo xtask test`, which requires the kernel's usable pages to
equal the boot stage's own count and the kernel's pages to equal what the
kernel file, the constants and the map's tables give, boots a structure
with a damaged marker and one with damaged map fields, and boots
structures with no root pointer, one at 2 GiB and one at 640 KiB
(`docs/boot.md`, "How it is tested").
