# How Bismuth boots

This explains what happens between pressing the power button and Bismuth's
first line of output, and why it is built this way.

## The pieces

**Firmware** is the software built into the motherboard. On modern PCs it
follows a standard called UEFI. When the machine powers on, the firmware
starts the hardware, then looks on each disk for a program to run.

**The boot disk** needs one FAT-formatted partition. The firmware looks there
for a file at a fixed path, `EFI/BOOT/BOOTX64.EFI`, and runs it. That file is
an ordinary program in the same format Windows uses for `.exe` files.

**Bismuth's boot stage** is that file. It is the `boot` package in this
repository, written in Rust and built for the `x86_64-unknown-uefi` target,
which produces exactly the kind of program the firmware can load.

## What the boot stage does today

The firmware calls the function `efi_main` and passes it a pointer to the
*system table*: a structure of pointers to services the firmware offers, such
as printing text.

The boot stage then does eight things:

1. **Writes `BISMUTH BOOT OK` to the serial port.** The serial port is an old,
   very simple device: send it a byte and the byte goes out on a wire. It
   needs no firmware help, which makes it the most dependable way to get text
   out of a machine this early.
2. **Prints a line on the firmware's console,** using the system table, so
   something also appears on the screen. It also notes where the ACPI root
   pointer is (see "The ACPI root pointer" below), for the hand-off; it
   prints nothing about it.
3. **Reads the kernel file and checks it.** It reads
   `EFI\BISMUTH\KERNEL.ELF` from the disk it was started from, hands the bytes
   to the `elf` reader (described below) and writes one more line to the
   serial port: either `BISMUTH KERNEL FILE OK entry=0xffffffff80001190
   segments=2 bytes=5280` (the numbers are an example), or a line starting
   `BISMUTH KERNEL FILE ERROR:` with the reason. The reasons are: file not
   found, file is empty, file is too large (the limit is 64 MiB), reading
   failed, or the name of the error the ELF reader returned.
4. **Copies the kernel into memory.** It checks that the file can be placed
   at the addresses it was linked for (the rules are listed under "The kernel
   file" below), asks the firmware for whole 4 KiB pages for each loadable
   segment, clears them and copies the segment's bytes in, starting at the
   same place in the first page as its address. It records, per segment,
   where its pages are, the kernel address they belong at, how many there
   are and their permissions. Then it reads the pages back and writes
   `BISMUTH KERNEL COPIED segments=2 pages=2 sum=0x108120a9f6b1b5b1` (the
   numbers are an example; the sum changes when the kernel's source, its
   build settings or the compiler change, but not with the folder it is
   built in; it can differ between a Windows and a Linux build, whose panic
   messages write source paths with different separators, see "The kernel
   file" below): the sum is a 64-bit FNV-1a checksum of every byte of those
   pages. A broken rule, or the firmware refusing pages, gets a line
   starting `BISMUTH KERNEL PLACE ERROR:` instead.
5. **Gives the kernel its addresses and a stack.** It builds new address
   tables that keep everything the firmware had and add each segment at
   its kernel address, with its own permissions, the kernel's stack
   below them and, below the stack, the window the hand-off structure
   will be written in, read-only (see "How the kernel is entered" below),
   and switches the processor to them (see "Address tables" below). Then
   it checks the tables in use, reads
   every byte of the kernel back through its kernel addresses, and writes
   `BISMUTH KERNEL PLACED segments=2 pages=2 sum=0x108120a9f6b1b5b1
   perms=r--,r-x wp=1`: the sum must be the same as in the `COPIED` line,
   `perms` gives each segment's permissions as the tables have them (`r`
   for read, `w` for write, `x` for execute), and `wp` gives the state
   the firmware left `CR0.WP` in: whether read-only pages also refuse
   writes from the most privileged code, which the boot stage and the
   kernel run as, so the kernel's read-only pages included (the boot
   stage only reports it). The same tables also hold the map of all
   physical memory (see "The map of physical memory" below), checked on
   its own and by reading the kernel's pages through it, which prints
   `BISMUTH PHYSICAL MAP base=0xffff800000000000 reach=256MiB blocks=128
   tables=2 sum=0x2c79818b343d0424` (QEMU with 256 MiB; the sum is the
   `COPIED` line's). Then it prints a line on the firmware's
   console, to show the firmware still works under the new tables.
   Then it reads the display mode the firmware's Graphics Output Protocol
   reports and prints `BISMUTH DISPLAY mode=0 of 30 width=1280 height=800
   format=1 per-line=1280 masks=0x0,0x0,0x0,0x0 base=0x80000000
   size=4096000` (QEMU's), or `BISMUTH DISPLAY none: ` and why (see "The
   display" below); neither stops the boot.
   Anything that goes wrong gets a line starting `BISMUTH KERNEL MAP
   ERROR:` instead: 5-level paging is on, the processor cannot mark pages
   no-execute or did not turn that on, the top-level entry the kernel
   goes under is already used, the firmware has no memory for the tables,
   the stack or the hand-off structure, the table builder refuses a
   segment, the stack or the hand-off window, a page of a segment, of the
   stack or of the window is missing or has the wrong frame or
   permissions, the guard page below the stack is mapped, or the bytes
   read back differ. A failure of the map of physical memory gets a line
   of its own, starting `BISMUTH PHYSICAL MAP ERROR:`.
6. **Leaves the firmware.** It reads the firmware's memory map and tells
   the firmware to step aside (see "Leaving the firmware" below), turns
   interrupts off, and writes `BISMUTH FIRMWARE LEFT descriptors=102
   usable=52425` (the numbers are an example): how many entries the map
   has, and how many 4 KiB pages of it are free for the kernel. The test
   build adds ` bs=0` (see below). If the
   firmware refuses, it writes a line starting `BISMUTH FIRMWARE EXIT
   ERROR:` instead: there is no memory map or exit service, asking for the
   map's size or reading the map failed, there is no memory for the map
   or for the hand-off's working space, the map no longer fits its
   buffer, its entries are smaller than the specification's, the exit
   failed, or the map changed twice in a row. The status is given where
   the firmware returned one.
7. **Builds the hand-off structure.** From the saved map it writes
   Bismuth's own memory map into the hand-off window, with the kernel's
   segments, its stack and its table frames marked as the kernel's, where
   the map of physical memory starts and how far it reaches, and where the
   ACPI root pointer is (see "The hand-off" below and `docs/handoff.md`).
   If the hand-off library
   refuses, it writes a line starting `BISMUTH HANDOFF ERROR:` instead:
   a firmware descriptor (named by its start) is unaligned, ends past
   2^52 or overlaps another, a range of the kernel's is not wholly the
   boot stage's memory, the working space is full, the structure
   needs more bytes than the window has, the map's fields break its
   rules, or the final memory map lists memory past the map's reach.
8. **Jumps to the kernel.** It writes `BISMUTH KERNEL JUMP
   entry=0xffffffff800013a0 stack=0xffffffff80000000
   handoff=0xffffffff7ffe0000` on the serial port (the entry point is an
   example; the stack's top and the hand-off window are fixed), then
   turns interrupts off, moves to the kernel's stack, puts the hand-off
   address in `rdi` and jumps to the entry point. The kernel loads its
   own processor tables and prints `BISMUTH KERNEL TABLES OK`
   (`docs/kernel.md`), reads the structure, prints `BISMUTH KERNEL MEMORY
   regions=41 usable=52425 kernel=101` (the numbers are an example),
   prints `BISMUTH KERNEL CHECKING PHYSICAL MAP base=0xffff800000000000`,
   checks the map of physical memory from its own side and prints
   `BISMUTH KERNEL PHYSICAL MAP blocks=128 tables=2 reach=256MiB
   frame=65093 stack=...` (QEMU with 256 MiB), reads the ACPI tables
   through the map and prints `BISMUTH KERNEL ACPI processors=1 more=0
   lapic=0xfee00000 ioapics=1 ioapic=0xfec00000 overrides=5 pic=1
   x2nmis=0 listed=6 read=6 skipped=0 stack=...` (`docs/kernel.md`, "The ACPI
   tables"), after a `BISMUTH KERNEL ACPI SKIPPED ...` line for each table
   it could not read and does without, sets up its frame tracker in
   usable memory and prints `BISMUTH KERNEL FRAMES covered=64838 held=160
   usable=52426 free=52421 in-use=5 bitmap=0x0000000000100000`, switches
   to a top-level table of its own, which replaces the one built here,
   and prints `BISMUTH KERNEL ADDRESS SPACE root=0x105000 dropped=2
   checked=35 frames=1`, maps the local interrupt controller and prints
   `BISMUTH KERNEL DEVICE lapic=0xfee00000 at=0xffff808000000000
   register=0x50014 version=0x14 entries=6 pat=0x7040600070406 frames=3
   in-use=9` (`docs/kernel.md`, "The kernel's own address tables" and
   "Device memory"), runs its leak test and prints `BISMUTH KERNEL LEAK
   TEST frames=2048 before=52417 during=50369 after=52417 in-use=9
   recount=52417` (`docs/kernel.md`, "Free memory"), sets up the
   interrupt controllers and prints `BISMUTH KERNEL PIC base=0x20
   masks=0xff,0xff`, `BISMUTH KERNEL LAPIC id=0 msr=0xfee00900
   spurious=0x1ff timer=0x10030 lint0=0x10700 lint1=0x400 error=0x10031
   esr=0x0 others=2 returned=1` and `BISMUTH KERNEL IOAPIC id=0
   at=0xfec00000 gsi=0 version=0x20 inputs=24 masked=24`, sets up its
   reference clock and prints `BISMUTH KERNEL CLOCK hpet at=0xfed00000
   period=10000000 bits=64 started=1 timers=3 checked=1 hpet=10019900ns
   pit=10015238ns`, calibrates its timer, lets it tick and prints
   `BISMUTH KERNEL TIMER clock=hpet lapic=62500431 measured=3 wide=1
   agreed=1 divide=16 asked=100 count=625004 ticks=10 elapsed=100080us
   stack=...` (`docs/kernel.md`, "The interrupt controllers" and
   "Calibrating the timer"), finds the MCFG
   among the ACPI tables, prints `BISMUTH KERNEL PCI ECAM segment=0000
   base=0xe0000000 buses=00-ff`, walks the PCI buses, printing one line
   per function such as `BISMUTH KERNEL PCI 0000:00:1f.2 vendor=0x8086
   device=0x2922 class=0x010601 header=0x80 bar4=io:0x6040
   bar5=m32:0x81010000`, and prints `BISMUTH KERNEL PCI WALK entries=1
   buses=1 functions=5 skipped=0 hosts=0 frames=0 in-use=9 stack=...`
   (`docs/kernel.md`, "The PCI buses"), looks among the functions it kept
   for an NVMe controller and, finding none on QEMU's default machine,
   prints `BISMUTH KERNEL NVME none: no function of class 01 08 02 among
   those the PCI walk kept` (with one, it sizes its first address
   register, maps it, turns memory decoding on and prints what its
   registers say, then resets it, waiting against its reference clock,
   turns its bus mastering off and prints `BISMUTH KERNEL NVME RESET
   ...`, then brings it up with admin queues of its own, asks it who it
   is and prints `BISMUTH KERNEL NVME ENABLE ...` and `BISMUTH KERNEL
   NVME IDENTIFY ...`: `docs/kernel.md`, "Reaching a device"), maps the frame
   buffer, clears the screen, draws the lines it printed so far and from
   then on draws every line there too, and prints `BISMUTH KERNEL SCREEN
   width=1280 height=800 format=bgr scale=1 cells=160x50 fb=0x80000000
   at=0xffff808000103000 frames=2 in-use=11 replayed=... lost=0`
   (`docs/kernel.md`, "The screen"), then `BISMUTH KERNEL OK` on the
   serial port and the screen, and stops.

Each failure gets its own line, and then the boot stage stops, putting the
processor to sleep in a loop, because it is the only thing running. There
is no screen to rely on and nobody to report to, so a clear message on the
serial port is the only way to learn what went wrong.

The memory map, the ACPI root pointer's address and the display reach the
kernel only through the hand-off structure; nothing else is passed to it.

### The ACPI root pointer

The firmware publishes a few tables of its own for the operating system
through the system table's *configuration table*: an array of entries,
each a GUID naming a table and the table's address (UEFI 2.10, section
4.3 for the system table's `NumberOfTableEntries` and
`ConfigurationTable` fields, section 4.6 for the entries). The ACPI root
pointer is one of them, named by one of two GUIDs from section 4.6.1.1:
`EFI_ACPI_TABLE_GUID` for ACPI 2.0 and later, `ACPI_TABLE_GUID` for ACPI
1.0. The boot stage takes the 2.0 entry's address if there is one, else
the 1.0 entry's (`boot/src/handoff.rs`, `acpi_root`), while boot services
still run, since the specification promises the table only then. It does
not search memory for the root pointer, and does not require it to be
aligned: QEMU's is at `0x0F77E014`. A GUID is compared by its bytes in
memory, where its first three fields are little-endian (appendix A).
With neither entry, or an unusable system table, the address is zero;
the boot stage does not stop for that, and the kernel reports it. Nothing
at the address is read or checked here: the kernel does that.

### The display

The firmware draws on the screen through its *Graphics Output Protocol*
(UEFI 2.10, section 12.9). Its current *mode* says how many pixels there
are, how a pixel holds a colour (the pixel format: red-green-blue or
blue-green-red bytes, bit masks, or no frame buffer at all), how many
pixels a line takes in memory, and where the *frame buffer* is: the
memory whose bytes are the pixels on the screen. Just before it leaves
the firmware, while boot services still run, the boot stage first asks
for the protocol on the firmware's console-output handle: its reference
to the active text-output device (`ConsoleOutHandle`, section 4.3).
It uses `OpenProtocol` (section 7.3.9). If the handle is absent, that
service is missing, the lookup fails or the returned interface is null,
it falls back to `LocateProtocol` (section 7.3.16), which gives the first
instance the firmware has on any handle. If both lookups fail, the
reported status is the fallback's, when it supplies one.

UEFI requires the console handle to support text output, but does not
require a Graphics Output Protocol on that same handle. This preference
uses one directly exposed there; it does not follow device paths to find
another graphics device associated with the console. The fallback can
therefore select a display other than the firmware's text console.

The boot stage reads the selected protocol's mode structure and copies
out the mode's 36 bytes of information and the frame buffer's address
and size (`boot/src/uefi/graphics.rs`). The firmware keeps those
structures while boot services run; copying them lets the kernel use
the information after those services end. A selected protocol with no
usable mode does not cause a second lookup on another display. The boot
stage does not change the mode, and it checks nothing about its layout:
what is recorded is decided in `boot/src/display.rs`, which has no
firmware code, and the
kernel checks the mode (`docs/kernel.md`, "The screen"). It records
nothing, which is not a failure, when there is no protocol, no mode
structure, mode information missing or shorter than 36 bytes, or a mode
without a frame buffer (`PixelBltOnly`, or an address of zero). The
hand-off structure carries what it recorded (`docs/handoff.md`,
version 1.3).

It prints one line, `BISMUTH DISPLAY mode=<n> of <n> width=<n>
height=<n> format=<n> per-line=<n> masks=<red>,<green>,<blue>,<reserved>
base=<address> size=<bytes>`, or `BISMUTH DISPLAY none: ` and one of `no
graphics output protocol, status <status>`, `the protocol gives no
mode`, `the mode information is missing or short, size <n>`, `the mode
has no frame buffer, format=<n> base=<address>`. QEMU's firmware on its
standard VGA device reports mode 0 of 30: 1280 by 800, format 1 (blue,
green, red, reserved bytes), 1280 pixels a line, masks zero (they mean
something only in the bit-mask format), the frame buffer at `0x80000000`
with 4,096,000 bytes, exactly what the mode uses: QEMU's own description
of the device (`info pci` in its monitor) gives its memory at
`0x80000000` to `0x80ffffff`, 16 MiB, and `info qtree` its resolution,
`xres = 1280`, `yres = 800`. With `-vga none` the firmware has no such
protocol and the line is `BISMUTH DISPLAY none: no graphics output
protocol, status 0x800000000000000e` (`EFI_NOT_FOUND`, appendix D).
With `-vga none -device ramfb`, whose frame buffer the firmware allocates
in the machine's memory, it reports mode 1 of 3: 800 by 600, format 1,
800 pixels a line, at an address that depends on its other allocations
(`0xe4cf000` with 256 MiB, `0x7e4cf000` with 5 GiB) and with 3,145,728
bytes, enough for the largest of the three modes, 1024 by 768; the kernel
refuses that frame buffer (`docs/kernel.md`, "The screen").

The firmware leaves its text console's screen as it is. The kernel clears
the selected display when it takes it over; on QEMU's standard VGA device
this is the same screen.

### Leaving the firmware

Until now the firmware owns the machine: its *boot services* hand out
memory, run its drivers and answer its timer's interrupts. Leaving it, by
the call `ExitBootServices`, ends all of that for good. From then on the
firmware does nothing unless asked through its few *runtime services*,
and the boot stage, then the kernel, is the only thing running. The
firmware's console, its disk and its memory allocation are gone with it.

The firmware only lets go if the boot stage shows that it knows the
current state of memory. The *memory map* is the firmware's list of every
range of physical memory and what it is used for: free, the firmware's
own, the boot stage's, holding ACPI tables, device registers, and so on.
Each version of the map has a *key*, and `ExitBootServices` takes the key
of the map last read. Any allocation changes the map and its key, so the
map must be read immediately before the call, after everything that
allocates. Then the map the kernel gets is the one in force when the
firmware stepped aside.

So the boot stage does this, once the kernel's pages, its tables, its
stack and the hand-off structure's pages are all allocated and the
firmware's console has printed its last line (the call takes the
console, so the compiler refuses a console call after it):

1. It asks the firmware how large the map is.
2. It allocates a buffer for the map (loader data, never freed), with
   room for eight entries more than asked for: allocating the buffer can
   itself split a free range into up to three, and the firmware may
   allocate for itself in between. The specification promises only the
   size with this answer, so the room is reckoned with the entry size the
   firmware states or the specification's 40 bytes, whichever is larger.
3. It allocates the hand-off builder's working space (loader data, whole
   pages, never freed): one region for each entry the buffer could hold
   at 40 bytes each, the smallest entry size the boot stage accepts, and
   two more for each of the ten ranges at most that it sets aside for
   the kernel (eight segments, the stack, the table frames), since one
   range can split a region in three and the builder counts its space
   before merging.
4. It reads the map into the buffer, and calls `ExitBootServices` with
   its key.
5. If the firmware answers that the key is stale, the map changed in
   between, so it reads the map again into the same buffer, without
   allocating, and tries once more. A second refusal, any other error, or
   a map that no longer fits is a failure. After a refused
   `ExitBootServices` only the firmware's memory services may be called,
   and the boot stage calls nothing but `GetMemoryMap`; the serial port
   and QEMU's exit device are written directly, not through the firmware.
6. It turns interrupts off at once: the firmware's timer and its
   handlers belonged to the boot services that have just ended. (Not
   before the call: if it fails, boot services keep running and expect
   interrupts as they left them. QEMU's firmware has already turned them
   off by the time the call returns.)

It counts the entries by stepping through the map by the entry size the
firmware states, which may be larger than the structure in the
specification (40 bytes; QEMU's firmware uses 48), and counts as usable
only the entries of type `EfiConventionalMemory`, through the same table
the hand-off structure uses (`docs/handoff.md`). An entry whose
attributes carry `EFI_MEMORY_SP` (memory set aside for a specific
purpose, section 7.2) is treated as `EfiReservedMemoryType` here and in
the hand-off structure, so it is never counted or reported as usable.

In the test build (`qemu-exit`), the boot stage reads the system table's
boot services pointer once the call has succeeded and adds it to the
`FIRMWARE LEFT` line as ` bs=<n>`; the boot test expects `bs=0`. QEMU's
firmware clears the pointer, and with the call left out it stays set, so
this shows the test that the call ran. The specification only says the
firmware should clear it, so this is evidence for the test, not a check
the boot stage makes on real hardware. Done by hand, a firmware call
made afterwards (printing on the firmware's console) also faults instead
of printing.

### The hand-off

Once boot services have ended, the boot stage builds the hand-off
structure (`docs/handoff.md`) with the `handoff` library, from the saved
map, in `boot/src/handoff.rs`: every firmware descriptor, stepping by the
entry size the firmware states, then the kernel's own ranges set aside:
each segment's pages, the stack's 16 pages and the whole block of table
frames set aside: 54 for the kernel's addresses and as many as the first
reading of the memory map called for the map of physical memory (two
under QEMU with 256 MiB), more than the map took if the second reading
needs fewer. It also records the map's
base and reach, the ACPI root pointer's address and the display. It writes the
structure into the hand-off window's pages,
allocated before the map was read, and never writes them again. Any
refusal stops the boot with a `BISMUTH HANDOFF ERROR:` line. The test
build with the `damage-handoff` feature also damages the structure's
marker once it is written, the one with `damage-physical-map` moves
the map's base 4 KiB off 2 MiB, and the one with `move-physical-map`
moves it by 512 GiB, under top-level entry 257, for the boot test. The
ones with `drop-acpi-root`, `move-acpi-root`, `unlisted-acpi-root` and
`ram-acpi-root` record no root pointer, one at 2 GiB, one at 640 KiB,
or one at 4 KiB in mapped usable RAM instead of the
firmware's, and the one with `damage-madt` flips one bit of the
firmware's MADT (the low bit of its OEM revision, byte 24) while boot
services run, finding it with the ACPI reader through the identity
mapping, so that its checksum fails. The one with `move-listed-table`
points the table of tables' first entry at 640 KiB, which the memory map
does not list, and sets its checksum again, so that the kernel must skip
that table and carry on. The one with `damage-mcfg` flips the same bit of
the firmware's MCFG, so that the kernel must skip it and do without the
PCI buses; the one with `damage-hpet` flips it in the firmware's HPET
table, so that the kernel must skip it and fall back to the interval
timer; the one with `damage-madt-copy` writes a copy of the MADT,
that bit flipped, over the table the table of tables lists first (QEMU's
FACP, which the kernel does not read, and longer than the MADT), so that
a damaged MADT is listed before the good one and the kernel must skip
the first and read the second. The one with `unreadable-tables` writes a
new table of tables over that same first table: the XSDT's header, nine
entries naming 640 KiB, then the XSDT's other entries, its length and
checksum set again, and points the root pointer's XSDT address at it,
setting its extended checksum again, so that the kernel must skip more
tables than it gives lines to.

### How the kernel is entered

The kernel's entry point is entered by a jump, never a call. Much of the
state below is the firmware's, inherited unchanged: the UEFI
specification (version 2.10), section 2.3.4 "x64 Platforms", says what
the firmware sets up before it starts a program like the boot stage, and
the boot stage changes only what is listed here as its own. The kernel
relies on all of it, and must not rely on anything not listed.

- **Privilege and mode:** the most privileged level (ring 0), in 64-bit
  long mode, with the firmware's segment descriptor table and its code,
  stack and data segments still loaded. The boot stage changes none of
  them.
- **Paging:** on, with 4-level tables (`CR4.LA57` is off; the boot stage
  checks), `CR4.PAE` on as long mode requires, and `CR3` pointing at the
  tables the boot stage built (see "Address tables" below). Each kernel
  segment is at its linked address with its own permissions. The stack
  is 16 pages (64 KiB) at `0xFFFF_FFFF_7FFF_0000` up to
  `0xFFFF_FFFF_8000_0000`, writable, not executable, cleared; the page
  below it, at `0xFFFF_FFFF_7FFE_F000`, is not mapped, so running off the
  stack faults instead of overwriting other memory. The hand-off window
  is 8 pages (32 KiB) at `0xFFFF_FFFF_7FFE_0000` up to
  `0xFFFF_FFFF_7FFE_8000`, read-only, not executable; the pages between
  it and the guard page are not mapped. All physical memory the kernel
  may use is mapped at `0xFFFF_8000_0000_0000` plus its physical
  address, read and write, not executable, as far as the reach the
  hand-off structure gives (see "The map of physical memory" below). The
  firmware's
  mappings are all still there in the lower half, the boot stage's
  among them, but the kernel must not rely on them: they go once the
  kernel has its own tables, which it builds once it tracks its free
  memory, keeping this table's entries 256 and 511 and dropping every
  other (`docs/kernel.md`, "The kernel's own address tables").
- **Memory the kernel must not reuse yet:** the lower levels of the
  tables in CR3 are the firmware's own, shared by the copied top-level
  table, and they live in memory the firmware lent for its boot services
  (`EfiBootServicesData`). So does its interrupt table, and the handlers
  that table points to are in boot-services code (`EfiBootServicesCode`).
  Its segment descriptor table was found in runtime-services data under
  QEMU's firmware; another firmware may keep it elsewhere. Boot services
  have ended, so boot-services code and data are the system's to take
  back, but the processor still reads all of it, and a device the
  firmware left able to reach memory may still be using it
  (`docs/kernel.md`, "What the firmware leaves, and what the reset
  leaves").
  The kernel must not reuse it until it runs on tables of its own and has
  loaded descriptor and interrupt tables of its own. The kernel's
  segments, its stack, the frames of the new tables (the map of physical
  memory's among them), the hand-off structure's pages, its working
  space and the memory map's buffers are loader data, which nothing else
  will take; the hand-off structure lists the first three as the
  kernel's and the rest as loader memory.
- **`IA32_EFER.NXE`:** on. The tables mark pages that may not run code
  with a bit that is reserved, and faults, while it is off. The boot
  stage turns it on if the firmware has not.
- **`CR0.WP`:** as the firmware left it, which the `PLACED` line reports.
  When it is clear, the kernel can write its own read-only pages.
- **Interrupts:** off (`RFLAGS.IF` clear), since just after boot services
  ended, and again in the jump. But the firmware's interrupt table is
  still loaded, so a non-maskable interrupt, a machine check or a fault
  in the kernel runs the firmware's handler, on the kernel's stack. That
  handler is in the lower half, which is still mapped, and in QEMU it
  still prints its report, but it belongs to the boot services that have
  ended. The kernel relies on that table and the firmware's segment
  table only until it has loaded its own, its first act after checking
  this state (`docs/kernel.md`).
- **Direction flag:** clear (`RFLAGS.DF`). The other bits of `RFLAGS` are
  undefined.
- **Stack pointer:** `0xFFFF_FFFF_7FFF_FFF8`, eight below the top. On entry
  to a function, System V x86-64 code expects the stack pointer plus 8 to
  be a multiple of 16, as it is just after a `call` has pushed a return
  address. The eight bytes at the stack pointer are zero.
- **`rdi`:** the hand-off structure's address, `0xFFFF_FFFF_7FFE_0000`,
  the start of the window. `rdi` is where a System V function takes its
  first argument (psABI section 3.2.3 "Parameter Passing"), so the entry
  stub leaves it alone and the kernel's Rust entry receives it as an
  ordinary argument. The structure is written in full, as
  `docs/handoff.md` lays it out, from the start of the window; the rest
  of the window is zero. Nothing writes the window after the jump, so
  the kernel may read it for as long as it runs on the boot stage's
  tables. Its pages are loader memory: once the kernel has its own
  tables, the window goes with them, so it must copy out what it needs
  first.
- **The other general-purpose registers are undefined.** The other
  control registers, and the floating-point and vector state, are as the
  firmware left them; the kernel is built not to use the floating-point
  and vector registers.
- **The firmware:** boot services have ended (`ExitBootServices`
  succeeded), so the firmware's console, disk and memory services are
  gone. The specification says the firmware should clear the system
  table's pointers to them, and QEMU's firmware does, but that is not
  guaranteed. Its runtime services remain, but nothing is passed to the
  kernel to find them with yet. Its ACPI tables stay where it put them;
  the hand-off gives the root pointer's address.
- **The serial port:** set to 115200 baud, 8 data bits, no parity, one
  stop bit by the boot stage, and written to by it and, until boot
  services ended, by the firmware.
  The kernel does not rely on that: it waits for the port to finish
  sending the boot stage's last bytes, then sets it up again the same way
  itself.

**What the kernel checks.** Its entry point is a short stub of a few
instructions (`kernel/src/cpu.rs`) that records the stack pointer (in
`rsi`) and `RFLAGS` (in `rdx`) before anything changes them, leaving
`rdi` as it is, then clears the direction flag, aligns the stack and
calls the kernel proper with the three. That checks, in
`kernel/src/entry.rs`, that interrupts were off, that the direction flag
was clear, and that the stack pointer was 8 below a multiple of 16 and
in the top half of the address range. If not, it prints `BISMUTH KERNEL
ENTRY ERROR:` and what is wrong (for example `interrupts are on`, or
`stack pointer not 8 below a multiple of 16: 0xffffffff80000000`) and
stops, with the kernel's failure code under `qemu-exit`. Then it loads
its own segment, task state segment and interrupt tables
(`docs/kernel.md`), and checks that the hand-off address is in the top half, on a page and the window's
address, makes the window into bytes (`kernel/src/handoff.rs`) and reads
the structure with the `handoff` library's reader. If either fails it
prints `BISMUTH KERNEL HANDOFF ERROR:` and what is wrong (for example
`the marker is wrong`) and stops the same way. After reading the structure,
the kernel looks for the physical map. Version 1.0 has none, so the kernel
prints `BISMUTH KERNEL HANDOFF ERROR: version 1.0 has no physical map`
and stops. With valid map fields it prints
`BISMUTH KERNEL MEMORY regions=<n> usable=<pages> kernel=<pages>`, giving
the number of regions, the reader's sum of usable pages, and the sum of the
pages of the kernel's own kind. Then it checks the map of physical memory from its
own side (`docs/kernel.md`, "The map of physical memory"). The rest of
the list it does not check: a broken mapping or a missing `NXE` makes it
fault instead, and the boot stage's own checks come first.

The stack cannot meet a kernel segment: its top is the lowest address a
segment may start at, the placement rules refuse a segment below it or
one that runs past the top of the address range, and
`elf/src/place.rs` fails to build if the stack's constants are moved
above it. The hand-off window lies below the guard page, so below the
stack and every segment, and the same file fails to build if its
constants move it onto the guard page or out of the stack's 2 MiB. The
stack, its guard page and the window lie in the 2 MiB below the
kernel's 2 GiB, which no segment shares, so they need one directory and
one last-level table of their own. Before the jump the boot stage looks
up every page of the stack in the tables in use and requires its own
frame, writable and not executable, requires the guard page to be
missing, and requires every page of the window to lead to its own frame,
read-only and not executable.

### Address tables

A program never uses physical memory addresses directly. Every address it
uses, for code or data, is a *virtual* address, and the processor turns it
into a physical one by looking it up in *address tables* (usually called
page tables) that the system sets up. On x86-64 they are four levels of
tables, each a 4 KiB page of 512 entries: the top-level table's entry
covers 512 GiB, the next level's 1 GiB, then 2 MiB, and the last level's
entries each name one 4 KiB page of physical memory. An entry also says
what the page allows: writing, running code, or only reading. The
processor finds the top-level table through a register called CR3, and
switching address tables is one write to CR3.

While the firmware runs, its own tables map the memory in its memory map
(the memory it hands out and its own) at virtual addresses equal to the
physical ones (the UEFI specification requires this), and that is how the
boot stage has been reaching memory so far. The kernel, though, is
linked to run at `0xFFFF_FFFF_8000_0000`, an address the firmware maps to
nothing. So the boot stage builds new tables:

1. It copies the firmware's top-level table, all 512 entries, into a new
   one. The copy points to the firmware's lower tables, so everything the
   firmware mapped, including the boot stage itself and the firmware's own
   code, stays where it was. Without this, the very next instruction after
   the switch would be at an address that no longer exists. It copies
   rather than editing the firmware's table, because the firmware may have
   mapped its tables read-only and may still need them unchanged.
2. It adds the kernel under entry 511, the one covering the top 512 GiB,
   which the firmware leaves empty: each segment's kernel address leads to
   the pages the segment was copied into, with write and execute allowed
   only as the segment's flags say. These tables are built by the
   `paging` library (`bismuth-paging`). If entry 511 were already used,
   the boot stage stops, rather than share it with the firmware.
3. It adds the map of physical memory under entry 256, which the firmware
   also leaves empty (see "The map of physical memory" below).
4. It loads the new top-level table into CR3.

Before mapping it checks that the processor uses 4-level paging, which is
all the library builds, and that it can mark pages no-execute, and turns
that feature on if the firmware has not, because the library marks pages
that may not run code with a bit the processor otherwise treats as an
error. The memory for
the tables comes from the firmware in one block: 54 frames, enough for
any kernel the placement rules accept, the stack and the hand-off window,
of which today's kernel, its stack and the window need six (the window
shares the stack's tables), and then the frames the map of physical
memory needs, counted from the memory map.

**What the `PLACED` line proves.** Each page of each segment is looked up
in the tables the processor is using (the address read back from CR3, so
a missing switch shows), by code separate from the code that built them,
and must lead to that segment's own frame with that segment's permissions.
Then every byte is read through the kernel addresses, so through the
processor's own lookup, and the sum must match the copy. Each page of the
stack is looked up the same way and must lead to its own frame, read and
write, and the guard page below it must not be mapped; each page of the
hand-off window must lead to its own frame, read-only. And the firmware
still prints on its console afterwards. That code at the kernel addresses
can run, on that stack, is shown next, by the kernel's own line.
**What it does not prove.** It does not show that read-only pages refuse
writes: the firmware decides that for now (`wp=1` means it does). It does not show the kernel is
ready to start: the firmware still owns the machine, and the tables still
hold all of its mappings, which the kernel replaces with its own: a
top-level table of its own that keeps entries 256 and 511, pointing at
the lower tables built here, and nothing else (`docs/kernel.md`, "The
kernel's own address tables"). This top-level table is then left unused,
and unreclaimed, among the frames set aside as the kernel's. And
it looks only at the kernel's own pages, so it does not show that nothing
else is mapped in the kernel's half of the address range; the map of
physical memory has a check of its own, below.

### The map of physical memory

The kernel reaches physical memory through a permanent map
(`docs/decisions.md`): all the memory it may use is always visible at
`0xFFFF_8000_0000_0000`, the start of the kernel's half, plus its physical
address, so reaching a physical address is one addition. The map lives
under top-level entry 256, which covers 512 GiB, and is made of 2 MiB
pages, readable and writable, never executable. The boot stage builds it
in `boot/src/physical.rs`, with the `paging` library's 2 MiB mapping,
before it leaves the firmware, and the kernel learns where it is from the
hand-off structure (`docs/handoff.md`).

**What it covers.** Every 2 MiB block that overlaps a descriptor of the
firmware's memory map of a type the map covers: UEFI types 1 to 7, 9 and
10 (UEFI 2.10, section 7.2), that is loader code
and data, boot-services code and data, runtime-services code and data,
conventional memory, ACPI reclaimable memory and ACPI NVS. In the
hand-off's terms those are the kinds usable, kernel, boot services,
loader, firmware runtime, ACPI reclaimable and ACPI preserved; the boot
stage and the hand-off library use the one rule, `Kind::in_physical_map`,
so they cannot disagree. Covered is not the same as the kernel's to
change: runtime-services memory and ACPI NVS are covered, writable, and
must never be touched. Left out, unless they share a 2 MiB block with
covered memory:

| Type | Number | Why it is left out |
|---|---|---|
| `EfiReservedMemoryType` | 0 | Not memory to use. Firmware lists device windows this way: QEMU's PCI Express configuration window (256 MiB at 0xE000_0000) and its 12 GiB reserved range at 1012 GiB |
| `EfiUnusableMemory` | 8 | The firmware found errors in it |
| `EfiMemoryMappedIO`, `EfiMemoryMappedIOPortSpace` | 11, 12 | Device registers, not memory; drivers will map them themselves |
| `EfiPalCode` | 13 | Processor firmware (Itanium) |
| `EfiPersistentMemory` | 14 | A storage-like device, which will get a mapping of its own |
| `EfiUnacceptedMemoryType` | 15 | Must not be touched before it is accepted |
| Any other number, and memory marked `EFI_MEMORY_SP` | | Not known to be memory the kernel may use; specific-purpose memory is read as reserved |

Because the map is made of 2 MiB blocks, a block that holds covered
memory is mapped whole, writable, so a left-out descriptor that shares it
is mapped too: that happens on every QEMU boot, where with 256 MiB the
firmware lists 512 KiB of reserved memory at 0xF6ED000, inside a block of
usable memory. A covered block can also hold bytes the firmware does not
list at all: block 0 holds the legacy hole from 640 KiB to 1 MiB. Such
bytes are reachable through the map but must never be touched through it. The map's
*reach* is the end of the last covered block: physical addresses below it
are in range, but a 2 MiB block below it that no covered descriptor
touches is left out, so reading it faults. With 256 MiB QEMU has none;
with 5 GiB the 2 GiB below 4 GiB hold no memory and are left out.

**How it is built.** Inside the step that builds the kernel's tables
(step 5 above), while boot services still run:

1. It reads the memory map (into a buffer of its own, loader data) and
   works out the reach and the tables: one directory per gigabyte that
   holds covered memory, and one directory-pointer table. It stops with
   `BISMUTH PHYSICAL MAP ERROR: memory at <start> reaches past 512 GiB` if
   covered memory reaches past what one top-level entry maps, and with
   `the memory map lists no memory` if there is none. Memory that is left
   out may lie anywhere.
2. It takes the frames for those tables in the same block as the kernel's
   tables, then allocates the stack and the hand-off window. Each
   allocation changes the memory map, so it reads the map again after the
   last one, and stops (`the memory map grew to need ... tables`) if it
   now needs more tables than it took.
3. It stops (`top-level entry 256 is already used`) if the firmware's
   top-level table uses entry 256, and otherwise maps every covered block
   from the second reading, runs of neighbouring blocks in one call.
4. After the switch to the new tables it checks the map in the tables in
   use, with code separate from the code that built it, going descriptor
   by descriptor rather than block by block: the first and last byte of
   every 2 MiB of every covered descriptor must reach itself, readable and
   writable, not executable; every 2 MiB of every left-out descriptor
   below 512 GiB must be missing unless a covered descriptor shares it;
   every mapped 2 MiB up to the end of the reach's gigabyte must hold
   covered memory and lie below the reach; and the tables taken must be
   exactly the count the second reading of step 2 calls for, so there is
   no last-level table under the map and no directory beyond those
   gigabytes. (The count from step 1 only sizes the block of frames and
   decides the `grew` refusal.) Then it reads every
   page of the kernel's copy through the map; their sum must be the
   copy's.
5. It prints `BISMUTH PHYSICAL MAP base=<base> reach=<n>MiB blocks=<n>
   tables=<n> sum=<sum>`.

Under QEMU with 256 MiB the line is `BISMUTH PHYSICAL MAP
base=0xffff800000000000 reach=256MiB blocks=128 tables=2 sum=...`, and
with 5 GiB `reach=7168MiB blocks=2560 tables=6`. A failure prints
`BISMUTH PHYSICAL MAP ERROR:` and the reason, then stops like the other
failures: the memory map could not be read, no frames or a refusal from
the table builder, a block missing, at the wrong place or with the wrong
permissions, a block mapped that should not be, a wrong count of tables,
or a sum that differs.

**A known weakness.** The kernel's read-only code and data are also
reachable through the map, at their physical addresses, and there they
are writable: a bug that writes through the map can change the kernel's
own code. Leaving them out needs smaller pages around the kernel and is a
later hardening task. Every other covered kind is writable through the
map too, the boot-services memory that holds the firmware's lower tables
among it.

**What it does not prove.** The check reads the tables the processor
uses, but it does not show that the processor refuses to run code from
the map or faults on a left-out block; the kernel's fault scenarios do
(`docs/kernel.md`). Beyond the gigabyte of the reach it relies on the
count of tables rather than looking at every address. And it takes the
permissions it expects from the same constant the builder uses; the
kernel's own check, with its own, is what would catch both being wrong.

### How the file is read

The firmware offers its services as *protocols*: a named set of functions,
looked up by a 128-bit identifier. The boot stage asks the firmware for a
protocol by identifier and gets back a pointer to the functions. The lookup
itself, and requests for memory, go through the *boot services table*, which
the system table points to. Three protocols are used:

1. The *Loaded Image Protocol*, asked about the boot stage itself, says which
   disk it was loaded from. That is how it finds the right disk without
   guessing: the kernel file is on the same disk as the boot stage.
2. The *Simple File System Protocol* on that disk opens its top-level folder.
3. The *File Protocol* opens the kernel file by path, finds its size (by
   moving to the end and asking where it is), and reads it.

The boot stage has no memory of its own to put the file in: nothing has set up
a heap, and the firmware still owns the machine's memory. So it asks the
firmware to allocate a block of the right size and reads the file into that. It reads the
whole file before checking anything, because the ELF reader works on a
complete block of bytes and every offset it follows has to be checked against
the file's real length.

## The kernel file

The kernel is the `kernel` package, a separate program from the boot stage.
The boot stage is a firmware program: it is in the format the firmware knows
how to load, and it can call the firmware's services. The kernel runs with
nothing underneath it, no firmware and no operating system, so it is built for
a different Rust target, `x86_64-unknown-none` (x86-64, no operating system).
That target produces an ELF file. `cargo xtask build` copies a lean copy of
it onto the boot disk at `target/esp/EFI/BISMUTH/KERNEL.ELF`, next to the
boot stage. Today the
kernel's entry function checks its entry state, loads its own processor
tables and writes `BISMUTH KERNEL TABLES OK`, reads the hand-off structure
and writes its `MEMORY` line, proves the map of physical memory and writes
its line, reads the ACPI tables and writes its `ACPI` line, then writes
`BISMUTH KERNEL OK` and stops the processor in a loop. If the kernel panics, it writes `BISMUTH KERNEL PANIC`
instead and stops; if it faults, it writes a `BISMUTH KERNEL FAULT` line
and stops (`docs/kernel.md`).

The file the linker makes is mostly debug information, which the boot stage
never reads. So `cargo xtask` writes two files from it next to the build,
under `target/x86_64-unknown-none/debug`: `bismuth-kernel.full`, with every
section, for a debugger, and `bismuth-kernel.lean`, with only the file
header, the program header table, the segments' bytes, the section header
table and the section names. The lean one goes on the boot disk, and on
every boot scenario's disk. The linker puts the file header inside the first
segment, so the header's offset of the section header table is loaded with
the kernel: both files therefore keep that table at the same offset, just
after the segments, and are the same bytes up to it. They load the same
pages, which `cargo xtask check` checks on the real files.

The kernel's bytes depend on its source, its build settings, the compiler
and, as the end of this paragraph explains, the operating system it is
built on, but not on the folder. The compiler records the folder it ran in, in the debug
information, so `cargo xtask` builds the kernel with
`--remap-path-prefix=<folder>=.`, which writes `.` instead. Paths in the
kernel's panic messages are already relative to the repository, or under
`/rustc/`, for the compiler's own library. `cargo xtask check` builds the
kernel in a copy of the repository in another folder and fails unless the
files are the same. A plain `cargo build` of the kernel, without
`cargo xtask`, still records the folder. Windows and Linux write those
relative paths with different separators, so the files may still differ
between the two.

**ELF** is the standard executable format on Linux and most other Unix-like
systems. A file starts with a *header* that says what kind of file it is, which
processor it is for, and the *entry point*: the address where execution
starts. The header points to a table of *segments*. Each segment is a piece of
the file that must be placed at a given address in memory, with permissions:
read, write, execute, or a mix. Loading an ELF file means copying each segment
into place and then jumping to the entry point.

The kernel is built to run at one fixed address, in the top 2 GiB of the
address range: its first byte goes at `0xFFFF_FFFF_8000_0000`. Its ELF file
is a *fixed-address executable*, so loading it needs no fixing up of
addresses. The settings that do this are in `.cargo/config.toml`. The kernel
has one loadable segment per kind of permission: one read-only, one read and
execute (the code), and one read and write for data it changes. The boot
stage copies the writable segment's initial values from the file and leaves
the rest of the segment zeroed. The kernel uses some of that memory for its
interrupt table and emergency stacks. Each segment starts on a page of its
own, so each can be given its own permissions.

**The reader** is the `elf` library (`bismuth-elf`). Given the bytes of a
file, it checks the header and the segment table and returns the entry point
and the loadable segments, or an error that says what is wrong. It accepts only
64-bit x86-64 programs. It does not load anything, and it ignores sections,
symbols and relocations.

It is written defensively because it runs inside the boot stage, on a file
read from disk, before anything else protects the machine. A damaged or
malicious file must produce an error, never a crash and never a read outside
the file. So the library is safe Rust, uses no allocation, and has lints that
make indexing, unchecked arithmetic, `unwrap` and panics build failures. Every
size and offset in the file is checked before it is used, and each segment it
reports lies inside the file.

Tests cover this in three ways:

1. **Unit tests** build a small valid ELF file in memory and check that it is
   read correctly and that each kind of damage gets the right error.
2. **A corruption test** damages the valid file 50,000 times (random bytes,
   header fields set to values at the edges, truncation) and checks that the
   reader only ever returns an error or segments that lie inside the file.
3. **`cargo xtask check` reads the real kernel file** and fails unless it finds
   at least one loadable segment. It also runs the placement rules in
   `elf/src/place.rs`, the same ones the boot stage runs: the file is a
   fixed-address executable, its entry point and every segment lie at or
   above `0xFFFF_FFFF_8000_0000`, each segment sits at the same place in a
   page in memory as in the file, no two segments share a 4 KiB page,
   together they take at most 16384 pages (64 MiB, the same as the file
   limit) in at most 8 segments, no segment uses the last page of the
   address range (its end would be 2^64, which the boot stage cannot read
   back), and the entry point is inside a segment that may be run.

## How it is tested

QEMU is a program that imitates a whole PC. `cargo xtask test` uses it:

1. It builds the boot stage and the kernel, both with their `qemu-exit`
   features, and copies the boot stage to
   `target/esp/EFI/BOOT/BOOTX64.EFI`. It also builds a second kernel file
   with the kernel's `panic-at-entry` feature, which panics as soon as it
   has printed its `MEMORY` line, a second boot stage with the boot
   stage's `damage-handoff` feature, which damages the hand-off
   structure's marker after writing it, a third with `damage-physical-map`,
   which moves the physical map's base in it off 2 MiB, a fourth with
   `move-physical-map`, which moves the base by 512 GiB to where nothing
   is mapped, five more with `drop-acpi-root`, `move-acpi-root`,
   `unlisted-acpi-root`, `ram-acpi-root` and `damage-madt` (kept in
   target/boot-no-acpi, target/boot-moved-acpi, target/boot-unlisted-acpi,
   target/boot-ram-acpi and
   target/boot-damaged-madt), one with `move-listed-table` (kept in
   target/boot-moved-table), one with `damage-mcfg` (kept in
   target/boot-damaged-mcfg), one with `damage-madt-copy` (kept in
   target/boot-damaged-madt-copy), one with `damage-hpet` (kept in
   target/boot-damaged-hpet), one with `unreadable-tables` (kept in
   target/boot-unreadable-tables), and one with `legacy-handoff`, which
   writes a version 1.0 hand-off (kept in target/boot-legacy). It builds
   one more kernel file for each of the kernel's `fault-*` features, which
   make one fault each once the kernel's timer line, its walk of the PCI
   buses, its NVMe line and its screen line are printed, on the kernel's own address
   table,
   one with `frames-no-room`, which cuts every usable region to 4
   pages before the kernel plans its frame tracker, one with
   `timer-masked`, which leaves the timer's entry masked for its ticks,
   two with `wait-at-end`, which halts at its last line instead of
   ending QEMU, one of them with `fault-invalid-opcode` too, and one with
   `screen-scroll`, which also prints forty lines more before its last
   so that the screen scrolls, for the scenarios that capture the screen
   (`docs/testing.md`, "The screen").
2. For each scenario below it lays out a separate disk folder, starts QEMU
   with UEFI firmware and presents that folder as a FAT disk, with 256 MiB
   of memory, or 5 GiB for the three scenarios that say so, and one
   processor, or two with room for four (`-smp 2,maxcpus=4`) for the one
   that says so, with no display device (`-vga none`) for the one
   that says so, with only QEMU's `ramfb` device (`-vga none -device
   ramfb`) for the one that says so, and on the q35 machine as QEMU makes
   it, or without its HPET (`-machine hpet=off`), or without its HPET and
   interval timer (`-machine hpet=off,pit=off`) for the two that say so,
   and with the machine's own devices, or more for the scenarios that say so
   (each NVMe controller's disk is written first to
   target/boot-scenarios/<scenario>.img: 1 MiB with a partition table for
   the controller the kernel reads, blank for `nvme-no-table` and for the
   one behind `pci-host-bridge`'s second host bridge). No window is
   shown, and the imitation serial port is connected to the test.
3. The firmware finds and runs the boot stage, as it would on a real PC.
4. The boot stage prints its lines. If anything failed, it then writes to
   a special QEMU device that makes QEMU quit with exit code 35. Otherwise
   it jumps to the kernel, which prints its own line and makes QEMU quit
   with codes of its own: 65 once it has printed `BISMUTH KERNEL OK`, 67
   if it panicked, refused its entry state or the hand-off structure,
   found the map wrong, could not read the ACPI tables, could not track
   its free memory, could not switch to its own address table, could not
   map the local interrupt controller, failed its leak test, could not set
   up the interrupt controllers, measure its timer or get its ticks,
   could not walk the PCI buses, or reported a fault. (33 was the boot stage's success before it started the
   kernel; nothing uses it now.)
5. A scenario passes if the serial output contains `BISMUTH BOOT OK` and then
   its expected lines in order, and QEMU exits with the expected code within
   the time limit. Where a number can only be known within limits, the
   expected line gives a range, written `[40000..=60000]`, that the printed
   number must fall in. A range written `[usable:40000..=60000]` also
   names the number, and a later expected line's `[=usable]` must then be
   the same number, `[=usable+70]` that number plus 70 and `[=usable-70]`
   that number less 70; in place of 70 can stand the name of a number
   named before, on an earlier line or earlier on the same one, as in
   `held=[held:0..=256] usable=[=usable-held]`: that is how the kernel's
   counts are held to the boot stage's. `[hex]` matches `0x`
   and every lowercase hexadecimal digit that follows, for an address the
   test cannot know; it cannot be followed directly by text that starts
   with such a digit. `[str:40]` matches a double-quoted string of at
   most 40 printable ASCII bytes (20h to 7Eh) with no double quote
   inside, for text a device gives that differs between QEMU versions;
   `[none|0]` matches one of the texts between the bars, the longest that
   fits tried first. Anything else fails, and the captured output is
   shown.
   If the firmware reports a processor exception (a line starting `!!!!
   X64 Exception Type`), for example because the kernel faulted, the test
   stops QEMU at once rather than wait for the time limit, since the
   firmware stops the processor after its report. A triple fault resets
   the machine, which QEMU's `-no-reboot` turns into exit code 0.

There are sixty-nine scenarios: the fifty-seven rows of the table below,
then the twelve fault scenarios described after it. "Started" stands for the lines
of a boot that gets as far as the kernel: `BISMUTH KERNEL FILE OK
entry=... segments=... bytes=...`, matching what the ELF reader finds in the same file, then
`BISMUTH KERNEL COPIED segments=... pages=... sum=...`, matching the pages
the test lays out from the file itself, then `BISMUTH KERNEL PLACED` with
the same numbers and each segment's permissions from its flags (`wp=`
exactly `0` or `1`), then `BISMUTH PHYSICAL MAP base=0xffff800000000000
reach=256MiB blocks=128 tables=2 sum=...` with exactly those figures (QEMU
lists memory from 0 to 256 MiB with nothing left out at 2 MiB, so 128
blocks in one directory) and the `COPIED` sum, then the firmware
console's `Bismuth kernel addresses
checked.`, then `BISMUTH DISPLAY mode=... of ... width=1280 height=800
format=1 per-line=1280 masks=0x0,0x0,0x0,0x0 base=0x80000000
size=4096000`, QEMU's mode (see "The display" above) with its
resolution named, then `BISMUTH FIRMWARE LEFT descriptors=... usable=... bs=0`
with from 1 to 512 descriptors and from 40000 to 60000 usable pages (QEMU
is given 256 MiB, 65536 pages, of which the firmware and the boot stage
keep some; QEMU's firmware leaves about 52500 free; counting every type
as usable, or stepping through the map by the wrong entry size, falls far
outside) and the boot services pointer cleared, then `BISMUTH KERNEL JUMP
entry=... stack=0xffffffff80000000 handoff=0xffffffff7ffe0000` with the
file's entry point, then the kernel's `BISMUTH KERNEL TABLES OK`, then its
`BISMUTH KERNEL MEMORY regions=... usable=... kernel=...` with from 16 to 256 regions (QEMU's 102
descriptors merge to 41), exactly the usable pages of the `FIRMWARE LEFT`
line of the same boot (counted by the boot stage from the firmware's
map, and summed by the kernel from the structure the boot stage built),
and as the kernel's own exactly the file's segment pages as the test lays
them out, plus the stack's 16 pages, the 54 table frames and the map's
tables of the boot stage's line, then `BISMUTH KERNEL CHECKING PHYSICAL
MAP base=0xffff800000000000`, then `BISMUTH KERNEL PHYSICAL MAP
blocks=... tables=... reach=...MiB frame=... stack=...` with the same
blocks, tables and reach as the boot stage's line, counted by the kernel
from its own side, a page below 256 MiB, and from 1 to 24576 bytes of
stack used by the proof (each scenario's figure is in
`snapshots/stack.txt`, as are the other three below: `docs/testing.md`,
"Stack figures"). So the usable memory the kernel
reports is tied to what QEMU was given. A boot that gets as far as the
kernel's normal end also expects, after that line, `BISMUTH KERNEL ACPI
processors=1 more=0 lapic=0xfee00000 ioapics=1 ioapic=0xfec00000
overrides=5 pic=1 x2nmis=0 listed=... read=... skipped=0 stack=...`:
what QEMU's q35 machine has, with one processor unless the scenario says
otherwise, from 1 to 64 tables listed, every one read (six, five without
the HPET), and from 1 to 24576 bytes of stack used by the reading
(`docs/kernel.md`, "The ACPI tables"),
then `BISMUTH KERNEL FRAMES covered=... held=... usable=... free=...
in-use=... bitmap=...`. The covered count ranges from the fewest usable
pages to every page below the reach. The kernel holds back all usable
pages below 1 MiB. The test accepts 1 to 256 held pages. A MiB holds
256 pages of 4 KiB each. The serial output gives no independent count
of usable pages below 1 MiB, so a partial holdback can pass if the
reported totals agree. The usable count must equal the `FIRMWARE LEFT`
line's usable pages less those held back. The test records the free pages
and expects 3 to 6 pages in use (74 to 114 with 5 GiB) for the region
copy and bitmap. That block must start at or above 1 MiB.
Then `BISMUTH KERNEL ADDRESS SPACE root=...
dropped=... checked=35 frames=1` with the kernel's own top-level table at
any address and from 1 to 256 of the boot stage's lower-half entries
dropped (2 seen; the exact count depends on the firmware build) and none
of its half (one besides 256 and 511 is refused with an error line), then `BISMUTH KERNEL DEVICE lapic=0xfee00000 at=0xffff808000000000
register=0x50014 version=0x14 entries=6 pat=0x7040600070406 frames=3
in-use=...`: the local interrupt controller at the ACPI line's address,
mapped at the start of the device area, its version register as QEMU's
holds it, the page attribute table as the processor starts with it,
three table frames, and in use the `FRAMES` line's pages plus the four
table frames, then `BISMUTH KERNEL LEAK TEST frames=2048 before=...
during=... after=... in-use=... recount=...` with exactly the free pages
of the `FRAMES` line less those four before, after and recounted, 2048
fewer during, and in use the same as the `DEVICE` line (`docs/kernel.md`,
"Free memory", "The kernel's own address tables" and "Device memory"),
then the interrupt controllers' and the timer's lines (`docs/kernel.md`,
"The interrupt controllers" and "Calibrating the timer"): `BISMUTH KERNEL
PIC base=0x20 masks=0xff,0xff`; `BISMUTH KERNEL LAPIC id=0
msr=0xfee00900 spurious=0x1ff timer=0x10030 lint0=0x10700 lint1=0x400
error=0x10031 esr=0x0 others=2 returned=1`, exactly, as QEMU's
controller reads back, its two other entries masked; `BISMUTH KERNEL
IOAPIC id=0 at=0xfec00000 gsi=0 version=0x20 inputs=... masked=...` with
from 1 to 120 inputs (24 seen) and every one masked, the same number;
`BISMUTH KERNEL CLOCK hpet at=0xfed00000 period=10000000 bits=64
started=1 timers=3 checked=... hpet=...ns pit=...ns` with the HPET and
the interval timer agreeing within the kernel's three attempts and each
time from 9,900,000 to 1,000,000,000 ns (the stretch is 10 ms of the
HPET, longer by however long a loaded host makes it last; 10,015,500 to
16,101,100 ns of the HPET seen); and `BISMUTH KERNEL TIMER clock=hpet
lapic=... measured=... wide=... agreed=... divide=16 asked=100 count=...
ticks=10 elapsed=...us stack=...` with the rate within 5% of 62,500,000 Hz
(59,375,000 to 65,625,000; 62,401,406 to 62,620,544 seen over 1,127
loaded boots, the widest seen and not a bound, against 62,105,555 to 66,035,689 with the single measurement
before, whose highest, 5.7% above, failed the test once in twelve runs:
`docs/kernel.md`, "Calibrating the timer", "Measured"), from 2 to 5 measurements, any number of them set
aside, and whether two agreed either way (with none agreeing the kernel
reports their median, still held to the 5%), the
periodic count the same range over 100, exactly 10 ticks, from 70,000 to
2,000,000 µs for them (from below the kernel's own floor of 70%; from
above only loosely, since under QEMU without acceleration their time
depends on the host: 91,502 to 184,034 µs seen over the same boots, not
a bound), and from 1 to 16,384 bytes
of stack; then the walk of the PCI
buses (`docs/kernel.md`, "The PCI buses"):
`BISMUTH KERNEL PCI ECAM segment=0000 base=0xe0000000 buses=00-ff`,
QEMU's one MCFG entry; one line for each of the five functions QEMU's
monitor lists for the machine (`info pci`): where each is, its IDs,
class, header type and which address registers it has, of what kind,
exactly, and the addresses in them as any (`[hex]`), since the firmware
chooses them (`docs/testing.md`, "What the expected lines depend on").
As one boot printed them:

```text
BISMUTH KERNEL PCI 0000:00:00.0 vendor=0x8086 device=0x29c0 class=0x060000 header=0x00
BISMUTH KERNEL PCI 0000:00:01.0 vendor=0x1234 device=0x1111 class=0x030000 header=0x00 bar0=m32p:0x80000000 bar2=m32:0x81011000
BISMUTH KERNEL PCI 0000:00:1f.0 vendor=0x8086 device=0x2918 class=0x060100 header=0x80
BISMUTH KERNEL PCI 0000:00:1f.2 vendor=0x8086 device=0x2922 class=0x010601 header=0x80 bar4=io:0x6040 bar5=m32:0x81010000
BISMUTH KERNEL PCI 0000:00:1f.3 vendor=0x8086 device=0x2930 class=0x0c0500 header=0x80 bar4=io:0x6000
```

(the host bridge, the display adapter, and the LPC bridge with its SATA
and SMBus functions), then `BISMUTH KERNEL PCI WALK entries=1 buses=1
functions=5 skipped=0 hosts=0 frames=0 in-use=... stack=...`, no
function skipped and no other host bridge, with in use exactly the
`LEAK TEST` line's (the I/O controller's and the HPET's pages, then bus
0, fit in the table the `DEVICE` line's mapping made) and from 1 to
32768 bytes of stack; then `BISMUTH KERNEL NVME none: no
function of class 01 08 02 among those the PCI walk kept`, the machine
having no NVMe controller (`docs/kernel.md`, "Reaching a device"); then `BISMUTH KERNEL SCREEN
width=... height=... format=bgr scale=1 cells=160x50 fb=0x80000000
at=0xffff808000103000 frames=2 in-use=... replayed=... lost=0` with the
display line's resolution, the scale and cells `kernel/src/screen.rs`
picks, the frame buffer mapped after the three controllers' pages and
bus 0's MiB, the two table frames that place calls for
(`screen::table_frames`: the 1000 pages reach from the first last-level
table, which the earlier mappings share, through a second into a third),
in use the walk's pages plus those two, and from 1 to 4096 bytes drawn
from before the screen was ready, none lost
(`docs/kernel.md`, "The screen"). Without an HPET the screen goes a page
sooner, at `0xffff808000102000`, with the same two frames; behind the
`pci-bridge` scenario's three buses at `0xffff808000303000`, again two
frames, in use one more for the walk's.

| Disk | Expected lines | Exit code |
|---|---|---|
| The real kernel file | Started, the ACPI line, then `BISMUTH KERNEL OK` | 65 |
| No kernel file | `BISMUTH KERNEL FILE ERROR: file not found` | 35 |
| An empty file | `BISMUTH KERNEL FILE ERROR: file is empty` | 35 |
| A file whose signature is damaged | `BISMUTH KERNEL FILE ERROR: ELF reader: BadSignature` | 35 |
| A file cut off in the middle of the segment table | `BISMUTH KERNEL FILE ERROR: ELF reader: ProgramHeadersOutsideFile` | 35 |
| The kernel moved to a low address with every loadable segment still aligned | `BISMUTH KERNEL PLACE ERROR: entry point below 0xffffffff80000000` | 35 |
| A nonempty loadable segment's header copied over another loadable header, so both describe the same pages | `BISMUTH KERNEL PLACE ERROR: segments 0 and 1 share a page` for the linked kernel, with the participating loadable segment numbers in file order | 35 |
| The last segment grown to 64 MiB | `BISMUTH KERNEL PLACE ERROR: ... pages, more than the limit of 16384` | 35 |
| The last segment grown by two pages the file does not fill | Started, with the pages and sum the test lays out from this file, the ACPI line, then `BISMUTH KERNEL OK` | 65 |
| The entry point moved to the start of the read-only segment | `BISMUTH KERNEL PLACE ERROR: entry point not in an executable segment` | 35 |
| The last segment moved onto the last page of the address range | `BISMUTH KERNEL PLACE ERROR: segment ... uses the last page of the address range`, naming the last segment | 35 |
| The real kernel file, on a processor without no-execute pages (QEMU's `-cpu qemu64,-nx`) | The `FILE OK` and `COPIED` lines, then `BISMUTH KERNEL MAP ERROR: the processor cannot mark pages no-execute` | 35 |
| The kernel file built to panic once it has read the hand-off | Started up to the `MEMORY` line, then `BISMUTH KERNEL PANIC`, and never `BISMUTH KERNEL OK` | 67 |
| The real kernel file, started by the boot stage built to damage the hand-off structure's marker | Started up to the `JUMP` line and the kernel's tables line, then `BISMUTH KERNEL HANDOFF ERROR: the marker is wrong`, and never `BISMUTH KERNEL OK` | 67 |
| The real kernel file, with the `legacy-handoff` boot stage writing a version 1.0 header and its real regions | Through `BISMUTH KERNEL TABLES OK`, then `BISMUTH KERNEL HANDOFF ERROR: version 1.0 has no physical map`, before memory, map proof, ACPI or frame reporting, without a fault or kernel success line | 67 |
| The real kernel file, started by the boot stage built to move the physical map's base off 2 MiB | Started up to the kernel's tables line, then `BISMUTH KERNEL HANDOFF ERROR: the physical map's fields are bad`, and never `BISMUTH KERNEL OK` | 67 |
| The real kernel file, started by the boot stage built to move the physical map's base by 512 GiB, under top-level entry 257 | Started up to the `MEMORY` line, then `BISMUTH KERNEL CHECKING PHYSICAL MAP base=0xffff808000000000`, then the kernel's `FAULT` line `vector=14 #PF error=0x0` with RIP in its code, RSP on its stack and CR2 under entry 257, and never `BISMUTH KERNEL OK` | 67 |
| The real kernel file, with 5 GiB (`-m 5G`: 2 GiB from 0 and 3 GiB from 4 GiB) | Started, with from 1200000 to 1310720 usable pages, `reach=7168MiB blocks=2560 tables=6`, and a page written above 4 GiB, the ACPI line, then `BISMUTH KERNEL OK` | 65 |
| The real kernel file, with two processors and room for four (`-smp 2,maxcpus=4`) | Started, then the ACPI line with `processors=2`: QEMU lists the two missing processors too, not enabled, and its MADT is revision 3, so `more=0`; then `BISMUTH KERNEL OK` | 65 |
| The real kernel file, started by the boot stage built to point the table of tables' first entry at 640 KiB, `listed-table-skipped` | Started, then `BISMUTH KERNEL ACPI SKIPPED entry 0: the table at 0xa0000 is in memory the map does not cover`, the ACPI line with one table fewer read and `skipped=1`, and the rest of a normal boot, then `BISMUTH KERNEL OK` | 65 |
| The real kernel file, started by the boot stage built to flip one bit of the firmware's MCFG, `mcfg-refused` | Started, then `BISMUTH KERNEL ACPI SKIPPED entry 3: the MCFG at [hex] fails its checksum` (QEMU's XSDT lists it fourth), the ACPI line with one table fewer read and `skipped=1`; then, in place of the walk's lines, `BISMUTH KERNEL PCI NO MCFG: the MCFG at [hex] fails its checksum` and `BISMUTH KERNEL PCI WALK entries=0 buses=0 functions=0 skipped=0 hosts=0 frames=0 in-use=...` with in use the `LEAK TEST` line's; the NVMe none line; the screen line with the frame buffer where bus 0's MiB would have been, at `0xffff808000003000`; then `BISMUTH KERNEL OK` | 65 |
| The real kernel file, started by the boot stage built to write a copy of the firmware's MADT with one bit flipped over the FACP, the table the XSDT lists first, `madt-copy-refused` | Started, then `BISMUTH KERNEL ACPI SKIPPED entry 0: the MADT at [hex] fails its checksum`, the ACPI line with one table fewer read and `skipped=1` and what QEMU's good MADT, listed after it, gives, and the rest of a normal boot, then `BISMUTH KERNEL OK` | 65 |
| The real kernel file, started by the boot stage built to write a table of tables naming 640 KiB nine times and then QEMU's other five tables over the FACP and point the root pointer at it, `skip-lines-limited` | Started, then `BISMUTH KERNEL ACPI SKIPPED entry <n>: the table at 0xa0000 is in memory the map does not cover` for each of entries 0 to 7, then `BISMUTH KERNEL ACPI SKIPPED 1 more`, never the line for entry 8, the ACPI line with nine tables fewer read than listed and `skipped=9` (`listed=14 read=5` seen), and the rest of a normal boot, then `BISMUTH KERNEL OK` | 65 |
| The real kernel file, with a USB controller (`-device qemu-xhci,addr=0x4`) and an NVMe controller over a 1 MiB image with a partition table (`-device nvme,serial=bismuth0,mdts=7,logical_block_size=512,drive=...,addr=0x5`, the image written by `xtask/src/gpt_image.rs`) added, `pci-devices` | Started, then the walk's lines with seven functions: the machine's five and `0000:00:04.0 vendor=0x1b36 device=0x000d class=0x0c0330 header=0x00 bar0=m64:[hex]` (xHCI) and `0000:00:05.0 vendor=0x1b36 device=0x0010 class=0x010802 header=0x00 bar0=m64:[hex]` (NVMe), as QEMU's monitor lists them, `buses=1 functions=7 skipped=0 hosts=0 frames=0`; then, in place of the none line, `BISMUTH KERNEL NVME 0000:00:05.0 bar0=m64:[hex] size=0x4000 version=1.4.0 entries=2048 contiguous=1 stride=4 timeout=7500ms pages=4096-65536 enabled=1 ready=1 fatal=0 frames=0 in-use=...`: the first address register sized at 16 KiB, as the monitor gives it, the registers as the capture stored with the NVMe library has them, no table frame and in use the walk's; then `BISMUTH KERNEL NVME RESET 0000:00:05.0 was-enabled=1 was-ready=1 wrote=1 enabled=0 ready=0 fatal=0 waited=...us was-master=1 master=0 command=0x3`: found enabled and ready, CC written, disabled and not ready after, no fatal status, the wait from 1 to 7,500,000 us (up to the controller's CAP.TO, which the kernel enforces itself, so a loaded host cannot fail it, and at least the one microsecond a moving clock gives, so a clock that does not move fails it; 60 to 120 us measured across runs), bus mastering found on and left off, the command register then reading I/O and memory decoding only; then `BISMUTH KERNEL NVME ENABLE 0000:00:05.0 msi=[none|0] msix=[none|0] asq=[hex] acq=[hex] data=[hex] aqa=0xff003f command=0x407 cc=0x460001 ready=1 fatal=0 waited=...us in-use=...`: the interrupt messages off, the kernel's three frames given as the admin queues and the buffer, 64 and 256 entries, bus mastering and Interrupt Disable on, CC enabled with 64- and 16-byte entries and 4 KiB pages, ready without fatal status within the same 1 to 7,500,000 us, three frames more in use; then `BISMUTH KERNEL NVME IDENTIFY 0000:00:05.0 model=[str:40] serial="bismuth0" firmware=[str:8] namespaces=[1..=4294967295] max-transfer=524288 waited=...us left=enabled`: the model and the firmware revision as any printable string of their fields, since they are QEMU's defaults and differ by version (under 11.1.0 `"QEMU NVMe Ctrl"` and `"11.1.0"`), the serial and `mdts=7` given on its command line, at least one namespace (256 under 11.1.0), MDTS 7 of 4 KiB pages, the completion within 1 to 7,500,000 us, and the controller left enabled; then its first read of the disk (`docs/kernel.md`, "The first read"): `BISMUTH KERNEL NVME NAMESPACE 0000:00:05.0 id=... blocks=2048 capacity=... block=512` (the identifier any but the two reserved, the capacity 1 to 2048, both QEMU's own), `BISMUTH KERNEL NVME IO 0000:00:05.0 granted=...,... sq=[hex] cq=[hex] data=[hex] entries=64,256 in-use=...` (the queues granted 1 to 65,535 each, three frames more in use), `BISMUTH KERNEL GPT 0000:00:05.0 copy=primary mbr=protective disk=B15A0001-2026-4E93-9A51-001122334455 entries=128 used=3 primary=ok backup=ok`, one `BISMUTH KERNEL GPT PARTITION 0000:00:05.0 index=... type=... first=... last=... name="..."` line for each of the image's three partitions, exactly as the image has them, and `BISMUTH KERNEL NVME LEFT 0000:00:05.0 reads=11 kept=6; left enabled with its admin queues and I/O queue pair 1, nothing outstanding`; then the screen line with the frame buffer 16 KiB further on, at `0xffff808000107000`, the same two frames, the driver's six frames in use besides; then `BISMUTH KERNEL OK` | 65 |
| The real kernel file, on `pci-devices`'s machine with the image's primary header's checksum wrong, its drive read-only (QEMU's firmware otherwise writes the primary back from the backup before the kernel runs), `nvme-gpt-backup` | `pci-devices`'s lines, but for the table: `BISMUTH KERNEL GPT 0000:00:05.0 copy=backup mbr=protective disk=B15A0001-2026-4E93-9A51-001122334455 entries=128 used=3 primary=header-checksum backup=ok`, the same three partitions, and `reads=7` on the `LEFT` line (block 0, block 1, the backup's header and array) | 65 |
| The real kernel file, on `pci-devices`'s machine with a blank 1 MiB image, read-only, `nvme-no-table` | `pci-devices`'s lines, but for the table: `BISMUTH KERNEL GPT 0000:00:05.0 none: block 0 is blank`, no partition line, and `reads=1` on the `LEFT` line | 65 |
| The real kernel file, on `pci-devices`'s machine with the 1 MiB `sfdisk` image read-only and the NVMe logical and physical block sizes both 4096, `nvme-4k` | As on `pci-devices`, but 256 blocks of 4096 bytes and capacity 1 to 256. Both GPT copies sound, the primary used, disk `6C2E4F8B-AD30-4F72-9B1C-2D3E4F506172`, two of 128 entries used: `EFI system` at blocks 6 to 69 and `Bismuth data` at 70 to 219. Still eleven reads and six frames kept | 65 |
| The `nvme-test-file` kernel on the `pci-devices` machine with a read-only FAT12 test volume, `nvme-file` | After the GPT partitions, `BISMUTH KERNEL DIR HELLO.TXT bytes=19`, then the same prefix with `EXTRA.BIN bytes=7` and `partition=1 files=2`, then `BISMUTH KERNEL FILE partition=1 name=HELLO.TXT bytes=19 text="Hello from Bismuth!"`, then `reads=16` on the `LEFT` line | 65 |
| The same kernel and machine with the file moved and its contents changed, `nvme-file-moved` | The directory lists only `HELLO.TXT` with `bytes=14`, then `files=1`, then `BISMUTH KERNEL FILE partition=1 name=HELLO.TXT bytes=14 text="Moved on disk!"`, then `reads=16` | 65 |
| The same kernel and machine with an empty root directory, `nvme-file-missing` | `BISMUTH KERNEL DIR partition=1 files=0`, then `BISMUTH KERNEL FILE ERROR: HELLO.TXT not found`, no file contents line and `reads=13` | 65 |
| The original file with a persistent QEMU read error at sector 587, `nvme-file-error` | After the same two directory entries and count as `nvme-file`, `BISMUTH KERNEL FILE ERROR: test disk read failed`, no payload, 15 completed reads and six frames kept. The second reset reports the same wait as LEFT, controller disabled and not ready, bus mastering off and command 0x403 | 65 |
| The original read-only file disk with a bad primary header checksum, `nvme-file-bad-primary` | GPT uses the backup, `primary=header-checksum backup=ok`. After all three partitions, no directory lines, `BISMUTH KERNEL FILE ERROR: unsupported test volume`, no payload and `reads=7 kept=6` with queues left enabled | 65 |
| The same disk with only the backup header checksum wrong, `nvme-file-bad-backup` | GPT uses the primary, `primary=ok backup=header-checksum`. The same partitions, no directory lines, file refusal and seven reads | 65 |
| A read-only `HELLO.TXT` split between clusters 5 and 19, `nvme-file-chain` | The directory lists only `HELLO.TXT` with `bytes=520` and `files=1`, then `BISMUTH KERNEL FILE partition=1 name=HELLO.TXT bytes=520 fnv1a=0xb2c5e95ad97d56f8` and `reads=19 kept=6` | 65 |
| The serial-only dialogue on the read-only disk with `LONG.TXT`, `nvme-file-console` | After each ready line send `ls`, `cat ../BAD`, `cat EXTRA.BIN`, `cat STALE.TXT`, `cat HELLO.TXT`, `cat LONG.TXT`, then `exit`. Require the three entries and count, a rejection, `Example`, `STALE.TXT not found`, the greeting, `bytes=520 fnv1a=0xc40e39ef8d53762`, the complete quoted data line and the exit line in that order, then `reads=33 kept=6` | 65 |
| The kernel file built with `nvme-stale-frames`, on `pci-devices`'s machine, `nvme-stale-frames` | `pci-devices`'s lines, with `BISMUTH KERNEL NVME STALE frames=3` before the `ENABLE` line: the kernel filled the three frames the tracker hands out next with a stale completion entry repeated (phase tag 1, the first command's identifiers, `0xA5` bytes besides) and gave them back, and the driver, taking those, cleared them and read them back zero, so the bring-up goes as on `pci-devices`. Without the clearing, the read-back refuses the first frame and the `ENABLE` line is an error line (`a frame for its admin queues did not read back as zero at ...`), which fails this scenario and `pci-devices` too (the leak test leaves those frames written). After `IDENTIFY` and before `NAMESPACE`, `BISMUTH KERNEL NVME STALE IO filled=3 zero=3` reports three more frames filled before allocation and all three found entirely zero before queue creation. The test kernel stops if either count differs from three | 65 |
| The real kernel file, with a PCI Express root port in slot 2, a PCI Express to PCI bridge behind it and a USB controller behind that, `pci-bridge` | Started, then the walk's lines: the root port `0000:00:02.0 ... class=0x060400 header=0x01 secondary=01 subordinate=02`, the bridge `0000:01:00.0 ... secondary=02 subordinate=02`, the controller `0000:02:01.0 ... class=0x0c0330`, every address register any address, and `buses=3 functions=8 skipped=0 hosts=0 frames=1` with one frame more in use; then `BISMUTH KERNEL OK` | 65 |
| The real kernel file, with a second host bridge in slot 9 rooting bus 0x80 (`-device pxb-pcie,id=pxb1,bus_nr=0x80,bus=pcie.0,addr=0x9`), a PCI Express root port on that bus and an NVMe controller over an empty 1 MiB image behind it, `pci-host-bridge` | Started, then the walk's lines: the machine's five and `0000:00:09.0 vendor=0x1b36 device=0x000b class=0x060000 header=0x00`, followed by `BISMUTH KERNEL PCI HOST 0000:00:09.0 is another host bridge; any buses it roots are not walked`, and `buses=1 functions=6 skipped=0 hosts=1 frames=0`: QEMU's monitor lists the root port on bus 128 and the controller on bus 129, which the kernel cannot find without the ACPI namespace (`docs/kernel.md`, "Other host bridges"), so the NVMe line is the none line; then `BISMUTH KERNEL OK` | 65 |
| Two sibling PCIe root ports, a read-only GPT disk on the first and USB on the second, `nvme-middle-bus` | Ports 00:02.0 and 00:03.0 lead to buses 01 and 02 respectively. NVMe at 01:00.0 then xHCI at 02:00.0, three buses, nine functions and one more table frame. After the walk all NVMe and GPT lines name 0000:01:00.0, including both good GPT copies, three partitions and 11 reads with six frames kept. Screen at 0xffff808000307000 | 65 |
| The root-bus NVMe controller with a 1 MiB controller memory buffer and a read-only GPT disk, `nvme-cmb` | The controller also has a prefetchable 64-bit BAR2. The usual reset leaves bus mastering off. `NVME ENABLE ERROR` reports the buffer a reset may leave enabled. No successful enable, Identify, namespace, I/O queue, GPT or LEFT line. Three admin frames stay in use | 65 |
| The ordinary NVMe controller with a read-only 1 MiB disk and 1024-byte logical and physical blocks, `nvme-1k` | Reset, enable and Identify succeed. `NVME NAMESPACE ERROR` reports the unsupported 1024-byte blocks. No namespace success, I/O queue or GPT line. `NVME LEFT` reports `reads=0 kept=3` with only the admin queues enabled | 65 |
| The real kernel file, started by the boot stage built to give no ACPI root pointer | Started, then `BISMUTH KERNEL ACPI ERROR: the hand-off gives no root pointer`, and never `BISMUTH KERNEL OK` | 67 |
| The real kernel file, started by the boot stage built to give a root pointer at 2 GiB | Started, then `BISMUTH KERNEL ACPI ERROR: the root pointer at 0x80000000 reaches past the map of physical memory`, and never `BISMUTH KERNEL OK` | 67 |
| The same, with 5 GiB | Started as with 5 GiB above, then `BISMUTH KERNEL ACPI ERROR: the root pointer at 0x80000000 is in a 2 MiB block the map leaves out`, and never `BISMUTH KERNEL OK` | 67 |
| The real kernel file, started by the boot stage built to give a root pointer at 640 KiB, in the legacy hole the memory map does not list but block 0 holds memory | Started, then `BISMUTH KERNEL ACPI ERROR: the root pointer at 0xa0000 is in memory the map does not cover`, and never `BISMUTH KERNEL OK` | 67 |
| The real kernel file, started by the boot stage built to give a root pointer at 4 KiB in mapped usable RAM, `acpi-root-in-usable-ram` | Started, then `BISMUTH KERNEL ACPI ERROR: the root pointer at 0x1000 is not in ACPI memory`, and never `BISMUTH KERNEL OK` | 67 |
| The real kernel file, started by the boot stage built to flip one bit of the firmware's MADT | Started, then `BISMUTH KERNEL ACPI ERROR: the MADT at [hex] fails its checksum` (QEMU's is at 0xf778000; the only MADT listed, so the line names it and no count), and never `BISMUTH KERNEL OK`. The kernel prints the MADT's skip line just before, which this scenario does not look for | 67 |
| The real kernel file, on a machine with no display device (`-vga none`) | Started, with `BISMUTH DISPLAY none: no graphics output protocol, status 0x800000000000000e` in place of the display line, no line for the display adapter (`0000:00:01.0`) and `functions=4` on the walk's line, and `BISMUTH KERNEL SCREEN none: the hand-off gives no display` in place of the screen line, then `BISMUTH KERNEL OK` | 65 |
| The real kernel file, on a machine whose only display is QEMU's `ramfb` device (`-vga none -device ramfb`) | Started, with `BISMUTH DISPLAY mode=... of ... width=800 height=600 format=1 per-line=800 masks=0x0,0x0,0x0,0x0 base=... size=3145728` in place of the display line, no line for the display adapter (`0000:00:01.0`, which `-vga none` leaves out; `ramfb` is not a PCI device) and `functions=4` on the walk's line, and `BISMUTH KERNEL SCREEN ERROR: the range shares a 2 MiB block the map maps at ...` in place of the screen line, then `BISMUTH KERNEL OK` | 65 |
| The kernel file built with `wait-at-end` | As the real kernel file; after `BISMUTH KERNEL OK` the test captures the screen, which must be the kernel's lines as the `display` library's reading console renders them, pixel for pixel, and ends QEMU (`docs/testing.md`, "The screen") | 0 |
| The kernel file built with `screen-scroll`, and so `wait-at-end`, `screen-scroll` | As the real kernel file, with forty lines `BISMUTH KERNEL SCROLL line=<n> ` and letters (`screen::scroll_line`; every fifth wraps, seven at 200 characters and the fortieth at 545 so it crosses the 512-byte line buffer) just before `BISMUTH KERNEL OK`: with the boot's own lines they scroll the 50 rows of cells many times. Then the test captures the screen and compares it as for the one above | 0 |
| The kernel file built with `wait-at-end` and `fault-invalid-opcode` | As the `fault-invalid-opcode` scenario below; after its `FAULT` line the test captures the screen, which must show that line too | 0 |
| The real kernel file, on a machine without an HPET (`-machine hpet=off`) | Started, as the real kernel's boot, but `BISMUTH KERNEL CLOCK pit channel=2 checked=0` and `clock=pit` on the timer line, the same ranges, and the screen a page sooner (`at=0xffff808000102000`, no HPET page before it, the same two table frames), then `BISMUTH KERNEL OK` | 65 |
| The real kernel file, started by the boot stage built to flip one bit of the firmware's HPET table, `hpet-refused` | Started, then `BISMUTH KERNEL ACPI SKIPPED entry 2: the HPET table at [hex] fails its checksum` (QEMU's XSDT lists it third), the ACPI line with one table fewer read and `skipped=1`; then, after the `IOAPIC` line, `BISMUTH KERNEL CLOCK FALLBACK to the interval timer: the HPET table at [hex] fails its checksum`, and from there the lines of the machine without an HPET above: the interval timer's `CLOCK` and `TIMER` lines and the screen a page sooner, though QEMU's HPET is there, since the kernel maps no HPET it refused; then `BISMUTH KERNEL OK` | 65 |
| The real kernel file, on a machine with neither an HPET nor an interval timer (`-machine hpet=off,pit=off`) | Started, up to the `IOAPIC` line, then `BISMUTH KERNEL TIMER ERROR: the reference clock did not move in 100000 reads` (about 3.4 s in all), and never `BISMUTH KERNEL OK` | 67 |
| The kernel file built to leave its timer's entry masked for the ticks | Started, up to the `CLOCK` line, then `BISMUTH KERNEL TIMER ERROR: no tick within 2000000 us`, after 2 s of the HPET (about 5.3 s in all), and never `BISMUTH KERNEL OK` | 67 |
| The kernel file built to cut every usable region to 4 pages before it plans its frame tracker | Started, the ACPI line, then `BISMUTH KERNEL FRAMES ERROR: no usable range holds the copy of the regions and the bitmap, pages: ...` with from 3 to 6 pages (5 seen), and never `BISMUTH KERNEL OK` | 67 |

Every scenario that reaches the kernel also expects `BISMUTH KERNEL TABLES
OK`, which the kernel prints once it has loaded its own tables, right after
the `JUMP` line and before it reads the hand-off structure. The fault
scenarios, one per deliberate fault, follow these: each is started up to
the kernel's timer line and its walk of the PCI buses, after its switch
to its own address table,
then expects the kernel's own `FAULT` line; they are described in
`docs/kernel.md`. Two of them are about that table: `fault-read-lower`
reads a lower-half address the firmware had mapped and must get a page
fault for it, and `fault-run-device` calls the device mapping and must
get a page fault for fetching from it; `fault-interrupts-on` faults with
interrupts on and the timer ticking. Without hardware
acceleration on the development machine, a 5 GiB boot that reaches the
kernel's end takes about 6 s, against 3 s for 256 MiB (each about 0.2 s
of it the calibration and the ticks, the calibration's measurements
20 to 50 ms of that), most of the
difference the kernel's frame tracker setting up over more memory
(`docs/kernel.md`, "Free memory"); one that stops before it takes about
2.3 s. With the screen in use, in one run of the boot test on a busier
machine, a 256 MiB boot to the kernel's end took 3.2 s, the same boot
without a display device 2.6 s, and the 5 GiB one 5.4 s. They were not
timed on the code host's machines.

The `qemu-exit`, `legacy-handoff`, `damage-handoff`, `damage-physical-map`,
`move-physical-map`, `drop-acpi-root`, `move-acpi-root`,
`unlisted-acpi-root`, `ram-acpi-root`, `damage-madt`, `move-listed-table`,
`damage-mcfg`, `damage-hpet`, `damage-madt-copy`, `unreadable-tables`,
`panic-at-entry`, `fault-*`,
`frames-no-room`, `nvme-stale-frames`, `nvme-test-file`, `nvme-test-console`, `timer-masked`, `wait-at-end` and `screen-scroll` features are off in normal builds. On a real PC nothing
answers at that port, so the writes are left out entirely.

## Why our own boot stage

The usual choice for a new operating system is an existing bootloader such as
Limine or GRUB. Bismuth does not use one, for three reasons:

- **The stack stays original.** Booting is part of the system we set out to
  write.
- **No external binaries.** Everything that runs comes from this repository
  and the Rust compiler.
- **It is small.** UEFI already does the hard work of starting the hardware
  and reading the disk. A boot stage is a few hundred lines.

The cost is that we must write, ourselves, the code that loads the kernel and
hands over the machine's memory map. That is well specified and a good first
piece of real systems work. The choice is easy to reverse: the kernel will
not depend on how it was loaded beyond a small, documented hand-off
structure.

## Where the firmware layouts come from

The structures in `boot/src/uefi.rs` and the files beside it follow the UEFI
specification (version 2.10), declared by hand, and their comments name the
sections: 2.3.4 for the identity mapping on x64, 4.3 for the system table
(and its console-output handle, its boot services pointer, read again
after the exit in the test build, and its configuration table fields),
4.4 for the boot services
table, 4.6 for the configuration table's entries and 4.6.1.1 for the two
ACPI GUIDs, whose byte order in memory is appendix A's, 7.2 for memory and page allocation and
for `GetMemoryMap`, the memory descriptor and its attribute bits
(`EFI_MEMORY_SP`), 7.3 for looking up a
protocol (`OpenProtocol`, section 7.3.9, and `LocateProtocol`, section 7.3.16,
entry 37 of the boot services table), 7.4 for `ExitBootServices`, 9.1 for
the Loaded Image
Protocol, 12.4 for text output, 12.9 for the Graphics Output Protocol
(its GUID, the protocol structure, its mode structure
`EFI_GRAPHICS_OUTPUT_PROTOCOL_MODE` and the mode information
`EFI_GRAPHICS_OUTPUT_MODE_INFORMATION` with its pixel formats), 13.4 for the Simple File System Protocol and
13.5 for the File Protocol; the status values are in appendix D. Only the
fields the boot stage uses are declared. The order of the calls that end
boot services, and the reading and count of the map's descriptors, are in
`boot/src/leave.rs`, and the building of the hand-off structure in
`boot/src/handoff.rs`; neither has firmware code.

The ELF layouts in `elf/src/lib.rs` follow the System V ABI's ELF
specification (chapters 4 and 5) and its x86-64 supplement, as the comments
there cite. The `damage-madt`, `damage-mcfg` and `damage-hpet` builds'
one write to the MADT, the MCFG or the HPET table, and the
`damage-madt-copy` build's copy of the MADT and
its one write to it, rely on the ACPI reader, whose layouts follow ACPI
6.5, chapter 5, and on the header's length being at byte 4 and its OEM
revision at byte 24 (section 5.2.6); the
`move-listed-table` build's writes on the checksum at byte 9 of the same
header and on the entries from byte 36 of the RSDT and XSDT, 4 and 8
bytes each (sections 5.2.7 and 5.2.8); the `unreadable-tables` build's
on those and on the root pointer's length at byte 20, XSDT address at
byte 24 and extended checksum at byte 32 (section 5.2.5.3).

The address table layouts in `paging/src/lib.rs` follow the Intel 64 and
IA-32 Architectures Software Developer's Manual, volume 3A, chapter 4
"Paging" (sections "4-Level Paging and 5-Level Paging" and "Access
Rights", and for 2 MiB pages the table "Format of a Page-Directory Entry
that Maps a 2-MByte Page"), and the AMD64 Architecture Programmer's
Manual, volume 2, chapter 5. The memory types the map of physical memory
covers are UEFI 2.10, section 7.2. The registers in `boot/src/cpu.rs` (CR0, CR3, CR4 and
`IA32_EFER`) follow the same Intel manual, volume 3A, chapter 2, sections
"Control Registers" and "Extended Feature Enable Register", and the AMD
manual, volume 2, chapter 3, section "System-Control Registers"; the
no-execute check reads `CPUID` leaf 80000001H (Intel volume 2A, the
`CPUID` entry; AMD volume 3, appendix E).

Interrupts are turned off after leaving the firmware with `CLI` (Intel
volume 2A). The jump to the kernel in `boot/src/cpu.rs` uses `CLI`, `CLD`, `LEA` and
`JMP` (Intel volume 2A, each instruction's entry), and the state it leaves
the stack and flags in is what the System V AMD64 psABI, section 3.2
"Function Calling Sequence", asks of a function's entry; the hand-off
address goes in `rdi`, a function's first argument under section 3.2.3
"Parameter Passing". The kernel's
entry stub in `kernel/src/cpu.rs` uses `MOV`, `PUSHFQ`, `POP`, `CLD`,
`AND`, `CALL` and `UD2` (Intel volumes 2A and 2B), and the flags it
checks in `kernel/src/entry.rs` are those of Intel volume 1, section
"EFLAGS Register". The kernel's
port access in `kernel/src/port.rs` uses `IN` and `OUT` (Intel volumes 2A
and 2B), and its serial port in `kernel/src/serial.rs` follows the
registers of the 16550 UART (the PC16550D data sheet).
