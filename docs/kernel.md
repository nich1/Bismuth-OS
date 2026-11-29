# How the kernel takes over the processor

The boot stage jumps to the kernel with the firmware's tables still loaded
(`docs/boot.md`, "How the kernel is entered"). The first thing the kernel
does after checking its entry state is replace them with tables of its own,
so that from then on a fault in the kernel is reported by the kernel. This
explains what those tables are, how they are loaded, what happens when the
processor takes a fault, how the kernel reaches physical memory and proves
the map it does that through, how it reads the ACPI tables through it,
how it tracks its free memory and tests that for leaks, how it moves onto
an address table of its own, what lies where in its half of the address
range, how it maps device memory, how it finds the devices on the PCI
buses, and what the fault scenarios in the boot test show.

## The three tables

An x86-64 processor finds three things through tables in memory that the
system sets up and points it at.

**The segment table** (the global descriptor table, GDT). On older x86
processors, every memory access went through a *segment*: a base address
and a size. In 64-bit mode segments are almost gone: bases and sizes are
ignored, and memory protection is done by the address tables instead. What
is left still matters, though. The code segment register, CS, names an
entry that says the code is 64-bit and which *privilege level* (ring) it
runs at: ring 0 for the kernel, ring 3 for programs. The stack segment, SS,
names one for the stack. A register holds a *selector*: an entry's index
times 8, plus the requested ring in the low bits. Bismuth's table, from the
`bismuth-descriptors` library, has entries for null (0x00, never used),
kernel code (0x08), kernel data (0x10), user data (0x1B) and user code
(0x23), in the order the fast system-call instructions will need, and the
task state segment's descriptor (0x28), which takes two entries.

**The task state segment** (TSS). The name is from 32-bit processors, which
could switch between tasks with it; 64-bit mode has no such switching. What
it holds now is stack pointers: the one to switch to when an interrupt
moves the processor from ring 3 to ring 0 (not used yet, since there is no
ring 3), and seven more, the *interrupt stack table*, that an interrupt
table entry can ask for by number. The processor finds the TSS through the
*task register*, loaded with `ltr` from the TSS's descriptor in the segment
table.

**The interrupt table** (the interrupt descriptor table, IDT). Each of the
256 *vectors* (numbers) has a *gate*: the address of the code to run, the
code segment to run it in, which interrupt stack to switch to (if any), and
whether interrupts are turned off on the way in. Vectors 0 to 31 are the
processor's *exceptions*: divide error is 0, invalid instruction 6, double
fault 8, general protection 13, page fault 14, and so on. The rest are for
devices and for software, which can raise one with `int n`. A gate also
says which rings may raise it with `int n`; for Bismuth only breakpoint (3)
and overflow (4) allow ring 3, since those exist for programs to use
(`int3`, `into`), and every other gate is for the processor and the kernel.
All 256 are *interrupt gates*, which turn interrupts off on entry.

## Why the kernel replaces the firmware's

The firmware's tables are the firmware's: they lie in memory the kernel
will not keep, their handlers are firmware code the kernel knows nothing
about, and they run on whatever stack was in use. In practice a fault in the
kernel printed the firmware's own report (a banner starting `!!!! X64
Exception Type`) and stopped, or, if the kernel's stack was what had gone
wrong, the processor could not even start that handler and reset the
machine without a word. The kernel also needs a TSS and user segments of
its own before it can ever run a program in ring 3.

## How the tables are loaded

`kernel/src/takeover.rs` builds the tables and `kernel/src/load.rs` holds
the instructions that load them. The order matters, because each step
needs what the one before it set up:

1. **Build.** The TSS gets the tops of the three emergency stacks (below),
   the segment table the library's entries and the TSS's descriptor, and
   the interrupt table one gate per vector, each leading to that vector's
   entry stub.
2. **`lgdt`** makes the new segment table current. Nothing changes yet:
   each segment register keeps a hidden copy of the entry it was loaded
   from, so the firmware's code segment is still in force.
3. **A far return** loads CS with the kernel's code selector. 64-bit mode
   has no instruction that loads CS directly, so the kernel pushes the
   selector and the address of the next instruction and "returns" to them
   with `retfq`.
4. **The data registers.** DS, ES and SS get the kernel's data selector.
   FS and GS get the null selector: nothing in the kernel uses them yet,
   null says so, and no register is left naming an entry of the
   firmware's table. Their bases are the one part of segmentation still
   used in 64-bit mode; a kernel that wants them sets them through
   model-specific registers, and must not count on a null load to clear
   them, since older AMD processors keep the old base.
5. **`ltr`** loads the task register from the TSS descriptor, which must be
   in the segment table just loaded. The processor marks that descriptor
   busy, a write, which is why the segment table is in writable memory.
6. **`lidt`** makes the new interrupt table current. It comes last so that
   every gate's code segment and stack are in force the moment an
   exception can first use them.
7. **Read back.** The kernel reads CS, DS, ES, SS, FS, GS and the task
   register and compares them with what it loaded. A missing far return
   would otherwise go unnoticed: everything keeps working on the firmware's
   code segment, since nothing in the kernel reloads CS.
8. **Write protection.** The kernel sets `CR0.WP` (below) and reads it back.

Then it prints `BISMUTH KERNEL TABLES OK` and goes on to read the
hand-off structure the boot stage left it, so that a fault while reading
it is reported by the kernel's own handlers. If anything is wrong it prints
`BISMUTH KERNEL TABLES ERROR:` and the reason instead, for example the
selectors it read back, and stops with the kernel's failure code.

Between steps 2 and 6 the firmware's interrupt table is still in use but
its gates name the firmware's code selector (0x38 in QEMU), which is past
the end of the kernel's 7-entry segment table. A fault in that window, or
one with `lidt` left out, cannot be delivered at all: the processor raises
a general-protection fault trying, then a double fault, then resets
(QEMU's interrupt log shows exactly that sequence). Interrupts are off, so
only a fault in these few instructions, a non-maskable interrupt or a
machine check could arrive there.

**The memory.** The tables and the stacks are statics: they are part of the
kernel's image, at fixed addresses in its writable segment, and need no
allocation. Rust does not let a static be written unless it says how that
is safe, so each is wrapped in a small type, `HandedOver`, around
`UnsafeCell`, which marks memory that may change behind Rust's back and so
puts it in writable memory. `takeover` writes each one exactly once,
through a raw pointer, before loading it; a flag makes a second call an
error. No Rust reference to their contents is ever made, so the processor's
own writes (the busy bit, pushes onto the emergency stacks) cannot break
what a reference promises. After loading, only the processor uses them.

## What happens when the processor takes a fault

When an instruction faults, the processor stops it and, through the gate
for its vector:

1. switches to the gate's interrupt stack, if it names one;
2. aligns the stack pointer down to a multiple of 16;
3. pushes SS, the old stack pointer, RFLAGS, CS and the address of the
   faulting instruction (RIP), eight bytes each;
4. for some exceptions, pushes an *error code*;
5. turns interrupts off (an interrupt gate) and jumps to the handler.

The error code is there when the vector alone does not say enough. A
general-protection fault (13) can come from many causes, and its error code
names the segment or gate involved, if any; a page fault's (14) says
whether the page was there at all, whether it was a write, whether it was
an instruction fetch, and so on. The address that was touched is not in the
frame: the processor puts it in the CR2 register. A double fault always
pushes zero. The other exceptions push nothing, and the library's exception
table says which do.

So the stack looks different for different vectors. The kernel's entry
stubs (`kernel/src/vectors.rs`), one per vector, make it the same: each
pushes a zero where the processor pushed no error code, then its vector
number, and jumps to one common piece that calls the Rust handler with the
stack pointer, the address of this frame:

| Offset | What | Pushed by |
|---|---|---|
| 0 | vector number | the stub |
| 8 | error code, or 0 | the processor, or the stub |
| 16 | RIP | the processor |
| 24 | CS | the processor |
| 32 | RFLAGS | the processor |
| 40 | RSP | the processor |
| 48 | SS | the processor |

The stubs are assembled by a loop from a mask built at compile time from
the library's exception table, so which vectors get a zero cannot disagree
with the table; a unit test checks the mask against the table and against
the manual's list, and another checks the frame's offsets.

The handler prints one line and stops, with exit code 67 under `qemu-exit`:

`BISMUTH KERNEL FAULT vector=14 #PF error=0x3 rip=0xffffffff800050f7 rsp=0xffffffff7fffff28 cr2=0xffffffff80000a32`

The name is the manual's mnemonic, `reserved` for a reserved vector, the
manual's name for the two exceptions it gives no mnemonic (2 and 9), and
`interrupt` for 32 to 255. `cr2` is printed for page faults only. No
handler returns yet, so the stubs save no other registers and nothing runs
`iretq`, the instruction that would return.

## Why three exceptions get their own stacks

A gate without an interrupt stack runs its handler on the stack in use.
That is no good when the stack itself is the problem. When the kernel's
stack runs down into its guard page, the first write that touches the
guard page raises a page fault; but delivering the page fault means
pushing its frame
onto the same, overflowed stack, which faults again. A fault while
delivering a page fault is a *double fault*. If the double fault were also
delivered on that stack, it would fault a third time, and a third fault
makes the processor reset. So the double fault's gate names interrupt
stack 1, a stack of its own (16 KiB, a static), and it is reported instead.

The non-maskable interrupt (2) and the machine check (18) get stacks 2 and
3 for a related reason: they are not caused by the instruction running, so
they can arrive at any moment, including one at which the stack pointer
cannot be trusted.

## Write protection

Ring-0 code can write a read-only page unless `CR0.WP` is set. The firmware
decides it until the kernel runs (the boot stage's `PLACED` line reports it
as `wp=`), so the kernel sets it itself, as part of taking over the
processor: it is one bit in a register the kernel owns, and without it the
read-only segments of the kernel would not be read-only to the kernel.
The bit is read before (into the value written) and after; if it does not
stay set, the kernel stops with `BISMUTH KERNEL TABLES ERROR: CR0.WP did
not stay set`. In QEMU the firmware already leaves it set (`wp=1`), so the
read-only scenario below would pass there even without the kernel's
write; on a machine whose firmware leaves it clear, the write is what
makes the read-only pages refuse the kernel.

## The map of physical memory

The boot stage maps all the physical memory the kernel may use at a fixed
place in the kernel's half (`docs/boot.md`, "The map of physical memory"),
and the hand-off structure says where it starts and how far it reaches
(`docs/handoff.md`). `kernel/src/physical.rs` is the only place in the
kernel where a physical address becomes one it can use: the map's base
plus the address, for a range that lies wholly inside the reach. An
address outside it is refused with an error, never a panic. Its `unsafe`
is a few small functions, each with its contract: read an entry of an
address table, copy a whole table, read and write eight bytes, lend a
range of bytes in place (for the ACPI tables, below), and lend words of
usable memory to be written (for the frame tracker's bitmap and the
frames it hands out, below), all through the map, and make the table
reader `translate` walks with; a block
inside the reach that holds no memory is not mapped, and the function that
turns an address into a usable one does not know which those are, so the
callers vouch for what they touch.

**The kernel's own proof.** Once it has read the hand-off structure, the
kernel checks the map from its side (`prove_map` in `kernel/src/main.rs`,
with the logic in `kernel/src/proof.rs`, which has no hardware code and is
tested through `xtask`). It does not rely on the boot stage's own check of
the map: it holds the map to the hand-off's regions itself.

1. It prints `BISMUTH KERNEL CHECKING PHYSICAL MAP base=<base>` with the
   base the hand-off states, before its first read through the map.
2. It reads CR3 and, with the `paging` library's `translate`, over a
   reader that copies each table out through the map and never hands out
   a frame, looks up the map's address of the top-level table's own frame
   from the table read through the map. It must lead back to that frame;
   otherwise the table read is not the one the processor uses (the base is
   not where the map is), and the kernel refuses with `the top-level
   table read through the map is not the processor's at <frame>`.
3. It walks every entry under the map's top-level entry (`check_map`),
   reading single entries through the map. The map must start at a
   top-level entry and fit in it, and the reach must be the end of the
   2 MiB block that holds the end of the covered memory the hand-off
   lists. The top-level and directory-pointer entries on the way must
   reference a table, allow writes and carry no bit the boot stage does
   not set but the accessed bit. Then one directory at a time it marks the
   blocks of that gigabyte that a region of a covered kind touches, in a
   64-byte bitmap, and compares each of the directory's 512 entries with
   it: a marked block must be mapped and an unmarked one must not, each
   mapped one as a 2 MiB page leading to its own physical address,
   writable, not executable, with no other bit but the accessed and dirty
   bits the processor sets; nothing at or past the reach may be mapped.
   The regions come from the final memory map and the map from an earlier
   reading, so a covered block that is not mapped is refused. A 1 GiB page
   or a table where a 2 MiB page should be is refused too. The 2 MiB
   blocks and the tables it found go on the kernel's line.
4. The address of its own code (`kernel_main`, which the entry stub calls)
   must lead to memory the hand-off lists as the kernel's, run but not
   written.
5. It writes a pattern to every eight bytes of a free page, the last page
   of the highest usable region, through the map, reads it all back, and
   puts back and reads back what was there. Usable memory is conventional
   memory the firmware gave up; boot-services memory is never chosen,
   since the firmware's lower tables and interrupt table still live there,
   and neither is page 0.

Then it prints `BISMUTH KERNEL PHYSICAL MAP blocks=<n> tables=<n>
reach=<n>MiB frame=<page> stack=<bytes>`, which the boot test holds to the
boot stage's line of the same boot: under QEMU with 256 MiB `blocks=128
tables=2 reach=256MiB frame=65093`, with 5 GiB `blocks=2560 tables=6
reach=7168MiB frame=1835007`, a page just below 7 GiB. Anything wrong
prints `BISMUTH KERNEL PHYSICAL MAP ERROR:` and the reason, and stops with
the kernel's failure code. The walk takes about as long as the earlier
count and search for a block that holds no memory together took, or less:
on the development machine under QEMU without acceleration, with 5 GiB,
two measurements gave about 23 million and about 40 million processor
time-stamp ticks, against about 80 million measured once for the earlier
code. The search for a block that holds no memory now runs only in the
`fault-read-hole` kernel.

**A map that is not at the stated base.** The kernel has no way yet to
recover from a fault, so if nothing is mapped at the base the hand-off
states, its first read through the map, in step 2, raises a page fault,
and the boot log ends with the `CHECKING` line and the kernel's own
report, `BISMUTH KERNEL FAULT vector=14 #PF error=0x0 ...` with `cr2` an
address inside the map as the hand-off states it. The `moved-physical-map`
scenario shows that, with the base moved by 512 GiB to top-level entry
257. What decides between a refusal and a fault is whether the address
the kernel reads the top-level table at is mapped: with the base moved by
2 MiB it is, and the kernel refuses at step 2, because what it read is not
the processor's table; with the base moved by 1 GiB on the 5 GiB machine
it is not, and the kernel faults.

**A corrupt map can fault too.** The walk reads each directory at the
address its directory-pointer entry names before it knows that address is
mapped: it refuses an address past the reach, but an entry that names a
table in a block below the reach that holds no memory makes the read
fault. The lookups the kernel makes with the `paging` library read tables
the same way and have the same gap. Such a map can only come from a fault
in the boot stage; the kernel checking a table's address against the
hand-off's regions before reading it is left for later.

**How deep the stack goes.** The kernel's stack is 64 KiB. Before the
proof the kernel fills the stack below its stack pointer with a marker
(`cpu::mark_stack`, a `rep stosq`), and after it finds the lowest word
that no longer holds the marker (`cpu::stack_used`, a `repe scasq`): the
`stack=` figure is how many bytes below the stack's top that is. Nothing
live can be below the stack pointer when it is filled: the kernel's target
has no red zone, interrupts are off, and the non-maskable interrupt and
the machine check have stacks of their own. The figure includes the
frame of `kernel_main` itself, so it grows with that function's locals
as well as with the proof: in the debug kernel the boot test runs it is
11,712 bytes (10,720 before the ACPI reading added its locals to
`kernel_main`, 11,280 before the free memory it keeps there, below,
11,424 before the switch to its own table and the device mapping, whose
results it keeps there too, 11,520 before the kernel's lines grew from
160 to 256 bytes for the PCI walk's, two of which are in that frame);
the test allows up to 24,576, so a
change that makes it much deeper fails there while 40 KiB of the stack are
still free. (The write test once kept its 4 KiB of saved words in an array
moved by value, copied several times without optimisation: 63,784 bytes,
less than 2 KiB from the guard page.) The tables `translate` reads are
copied 4 KiB at a time onto the stack; the walk reads single entries and
keeps one 64-byte bitmap.

**A known weakness.** The kernel's read-only code and data are reachable
through the map at their physical addresses, and there they are writable.
`CR0.WP` and the read-only mapping at the kernel's own addresses do not
protect them from a write through the map. Leaving them out needs smaller
pages around the kernel and is a later hardening task.

## The ACPI tables

The firmware describes the machine in the ACPI tables (ACPI 6.5, chapter
5). The way in is the *root pointer* (RSDP), which names a *table of
tables*: the XSDT, with 64-bit addresses, from ACPI 2.0 on, or the older
RSDT, with 32-bit ones. That lists every other table, among them the
*interrupt controller table* (MADT, signature `APIC`), which lists each
processor's local interrupt controller (local APIC), the I/O interrupt
controllers (I/O APICs) that devices' interrupt lines reach, and the
*interrupt source overrides*: ISA lines that reach another input than
their number (on QEMU the timer's line 0 reaches input 2). The boot stage
finds the root pointer through the firmware's configuration table and
passes its address in the hand-off structure (`docs/handoff.md`); the
kernel reads the tables once it has proved the map, through the map, in
`kernel/src/acpi.rs`, which has no hardware code and is tested through
`xtask`. Every byte of them is parsed by the `bismuth-acpi` library.

**What may be read.** The kernel reads only memory the hand-off lists as
ACPI reclaimable or ACPI preserved, wholly, inside the map's reach
(`acpi::allowed`): a range may span neighbouring regions of those kinds,
cross pages and 2 MiB blocks, but every byte must be in one. Those kinds
are covered by the map, and the proof found every block that holds
covered memory mapped, so no read can fault. A range that leaves ACPI
memory is refused before anything is read. The reach is checked first,
so a range that ends past it is refused as past the reach whatever its
earlier bytes lie in; otherwise the refusal says what the range's first
byte outside ACPI memory lies in: in a 2 MiB block that holds no covered
memory, which the map leaves out and which would fault; in memory the map
does not cover in a block it maps for the covered memory it also holds
(reserved memory, a device's registers, or bytes not listed at all, such
as the legacy hole at 640 KiB): mapped, but not to be touched; or in
covered memory of another kind. `Physical::address` only knows the
reach, so this check is what keeps the reads off unmapped blocks.

**How a table is read.** First its 36-byte header, whose length says how
long the whole table is (`bismuth_acpi::Header`); then exactly that many
bytes, checked again against the regions, which go to the reader, so its
"length past the end" error stays meaningful. The root pointer is read in
up to three steps as `Rsdp::length` asks: 20 bytes, then 36 if its
revision is 2 or more, then its stated length. The bytes are not copied:
`Physical::bytes` lends them in place as a slice for as long as the
reading lasts, which needs no heap and none of the 64 KiB stack however
long the table is (the MADT grows with the number of processors). Its
contract is that the bytes are mapped and that nothing writes them while
the slice lives; memory the hand-off lists as ACPI reclaimable or ACPI
preserved meets it today for the tables read here: nothing in the kernel
writes those kinds, and although the firmware does write some ACPI
preserved memory while the system runs, of the tables it rewrites only
the FACS, which the kernel does not read. No reference into the map
outlives the reading.

**The order.** The hand-off's root pointer; the XSDT if the root pointer
names one (revision 2 or more and a non-zero address), else the RSDT, and
it must have the signature the root pointer said; then, in the order the
table of tables lists them, the header of each table until one is the
MADT, which is read whole. A listed table that may not be read stops the
reading, even if it is not the MADT. The reading comes before the
deliberate faults, which now run on the kernel's own address table and
so after the switch; the local interrupt controller's address it gives is
what the kernel maps first.

**The line.** `BISMUTH KERNEL ACPI processors=<n> more=<n>
lapic=<address> ioapics=<n> ioapic=<address> overrides=<n>
pic=<0 or 1>`, under QEMU with one processor:

`BISMUTH KERNEL ACPI processors=1 more=0 lapic=0xfee00000 ioapics=1 ioapic=0xfec00000 overrides=5 pic=1`

- `processors`: local APIC entries (type 0) that are enabled, and x2APIC
  entries (type 9) that are enabled and whose ID no local APIC entry
  has, whatever the ID, since firmware may list a processor in both
  forms. Firmware uses the x2APIC entry for IDs of 255 and up, which do
  not fit the older entry.
- `more`: entries not enabled but "online capable", which can be brought
  online while the system runs. The flag means something only from MADT
  revision 5 and only when "enabled" is clear, so below revision 5 this
  is 0. QEMU's MADT is revision 3.
- `lapic`: the local APICs' physical address, from the first local APIC
  address override (type 5) if there is one, else the table's 32-bit
  field.
- `ioapics` and `ioapic`: how many I/O APICs (type 1) and the address of
  the first in table order, or `none`.
- `overrides`: how many interrupt source overrides (type 2).
- `pic`: whether the two legacy 8259 controllers are present (the
  `PCAT_COMPAT` flag).

Addresses are hexadecimal without leading zeros. Programming the
controllers, masking the legacy ones and honouring the overrides is for
a later task; this only reports what is there.

**When it goes wrong.** Each way is its own line, `BISMUTH KERNEL ACPI
ERROR: ` and then either `the hand-off gives no root pointer` (the
firmware gave none, or the structure is older than 1.2), or `the <what>
at <address> <problem>`, where `<what>` is `root pointer`, `RSDT`,
`XSDT`, `table` (a listed table, while its header is read) or `MADT`, and
`<problem>` is one of the refusals above (`reaches past the map of
physical memory`, `is in a 2 MiB block the map leaves out`, `is in memory
the map does not cover`, `is not in ACPI memory`), what the reader
refused (`has the wrong signature`, `fails its checksum`, `fails its
extended checksum`, `states a length shorter than its fields`, `states a
length past its bytes`, `names no table of tables`, `is not a whole number
of entries`, `has an entry too short for its type at offset <n>`, `has an
entry running past its end at offset <n>`, `is cut short`), or `lists no
MADT`. For example `BISMUTH KERNEL ACPI ERROR: the MADT at 0xf778000
fails its checksum`. No revision is refused: the reader takes any root
pointer revision below 2 (1 is not defined) as the 20-byte form and any
from 2 as the longer one, whose length and extended checksum must hold,
and a table's revision only says which fields it has.

**Then the kernel stops,** with its failure code, like its other errors:
the next tasks, which set up the interrupt controllers, cannot work
without these tables, and a kernel that carried on would only fail later
and less clearly. QEMU always gives a root pointer, so only the scenarios
that take it away on purpose see the error.

**A known limit.** On real firmware the tables can lie in memory the map
leaves out or does not cover, such as reserved memory, or in memory of
another kind; today that is a clean error line naming the table and its
address, and giving such memory a mapping of its own, or accepting other
kinds, is a later task.

## Free memory

Once it has read the ACPI tables, the kernel takes stock of the memory it
may hand out, with the `bismuth-frames` tracker (`frames/src/lib.rs`),
which keeps two bits per 4 KiB frame in a bitmap it is lent. What goes to
the tracker, where its bitmap goes and what the counts must be are decided
in `kernel/src/frames.rs`, which has no hardware code and is tested
through `xtask` on the region lists of real 256 MiB and 5 GiB boots and on
awkward ones; `track_frames`, `free_memory` and `LeakMemory` in
`kernel/src/main.rs` lend it the memory through the map.

**What the tracker is given.** Only memory the hand-off lists as usable:
conventional memory the firmware gave up. Never boot-services memory (the
firmware's lower address tables and its interrupt table live there while
the kernel still runs on the boot stage's tables), never loader memory
(the hand-off window, the saved memory map and the builder's working
space among it), and never the kernel's own, firmware runtime, ACPI,
device, persistent or reserved memory. Ranges come from the regions,
never from the map's 2 MiB blocks, which can hold bytes that are not
memory. The tracker covers the frames from the first one it is given to
the end of the last; the gaps between regions are covered but never made
usable, so they are never handed out.

**What is held back.** All usable memory below 1 MiB. That keeps frame 0
out, and the low pages starting the other processors will need: their
start-up code must sit on a page below 1 MiB. QEMU's firmware lists 0 to
0xA0000 as usable, so 160 pages are held back on both machines, and 159
with two processors, where the firmware keeps one low page for starting
the second itself; the `held=` figure on the line says how many. 640 KiB
is far more than
starting the processors needs, but it is 0.24% of the smallest machine
the boot test runs, and the rule is the simplest that keeps frame 0 and
the start-up page out.

**The block.** The tracker's bitmap and the kernel's copy of the regions
share one block of whole pages in usable memory: first the copy, three
words per region (its start, its pages and its kind's number), then the
bitmap, two words per 64 frames covered. The block goes at the start of
the first usable range at or above 1 MiB, in address order, that holds it
whole; neighbouring usable regions are not joined to hold it (the boot
stage's builder merges them anyway). Its frames are given to the tracker
alone first and allocated, so they are in use from the start and no
allocation can hand them out; then the rest of that range and every other
range are added. With 256 MiB the block takes 5 pages at 1 MiB, with
5 GiB 113 (the tracker covers 7 GiB less 1 MiB, the 2 GiB hole below
4 GiB and smaller reserved pieces among it, about 2.05 GiB that is not
usable). If no range holds it, the kernel
prints `BISMUTH KERNEL FRAMES ERROR: no usable range holds the copy of the
regions and the bitmap, pages: <n>` and stops.

**The copy of the regions.** The hand-off window is loader memory, which
will be reused one day, so the kernel copies the regions into the block
and from then on reads only the copy. At most 256 regions are copied; a
hand-off listing more is refused with `the hand-off lists more regions
than the kernel copies (256): <n>`, never cut short. QEMU's machines list
40 to 43 (41 with 256 MiB and 40 with 5 GiB for this kernel), and the
boot test allows from 16 to 256. The copy costs no static and no stack:
it lies in the block, 24 bytes a region.

**Where the tracker lives.** In a value `kernel_main` keeps (`Memory`,
with the copy and the plan, about 150 bytes), which lives as long as the
kernel because that function never returns. Later steps, such as the
kernel building its own address tables, borrow it mutably to allocate.
Nothing large is on the stack: the bitmap and the copy are in the block.
It adds its size to the frame of `kernel_main`, so to the `stack=`
figure (11,280 to 11,424 bytes). When an interrupt handler needs to
allocate, the value moves into one static behind a lock; that moves a
small value and changes nothing else.

**How the memory is lent.** `Physical::usable_words` lends words through
the map to be written, for as long as the caller says, after holding them
to the regions it is given: the address must start a page, every byte
lie inside the reach and in regions listed as usable, which may be
several neighbouring ones (`physical::not_usable`); a range that strays
into a gap or any other kind is refused before anything is touched.
Usable memory is covered by the map, so the proof found every block that
holds it mapped. Its contract is exclusive use: memory the tracker has
not handed to anyone else, or has handed to the caller, which nothing
else in the kernel touches and no other slice from it covers. The block
is lent once, for good; the leak test's frames are lent one at a time,
only inside what the tracker covers and never inside the block.

**The line.** `BISMUTH KERNEL FRAMES covered=<n> held=<n> usable=<n>
free=<n> in-use=<n> bitmap=<address>`: frames the tracker covers, the
usable pages held back below 1 MiB, the frames given to the tracker, free,
in use (the block), and where the block is. With 256 MiB:

`BISMUTH KERNEL FRAMES covered=64838 held=160 usable=52426 free=52421 in-use=5 bitmap=0x0000000000100000`

and with 5 GiB `covered=1834752 held=160 usable=1297606 free=1297493
in-use=113`. Before printing it the kernel checks the running counts are
the ones the plan worked out and that a recount of the bitmap agrees.
The boot test holds `usable` to the boot stage's usable pages of the same
boot less the `held` figure, and the leak test's figures to these.

**What one allocation costs.** The tracker searches up from the lowest
group of 64 frames that may hold a free one, one word per group
(`frames/src/lib.rs`, "Cost"). With 5 GiB it covers 1,834,752 frames,
28,668 groups: a run of allocations costs about one word each, but with
memory nearly full and frees and allocations in turn, one allocation can
examine up to 28,668 words, the whole bitmap's free words. With 256 MiB
that is 1,014.

**The leak test.** Once the kernel runs on its own address table and has
mapped the local interrupt controller (below), so that the tables have
taken their frames, the kernel allocates 2048 frames,
more than the first range above 1 MiB holds on QEMU's machines, so the
allocations cross the gaps between regions. It writes each whole frame
through the map: in its first word the address of the frame allocated
before it, in the rest a pattern of its address and the word's index.
Then from the last back to the first it reads every word back and frees
the frame. A frame that is not real memory does not read back; two
addresses that reach the same memory read back as the later one; a
frame handed out twice is refused when it is freed the second time. The counts with the frames allocated
must be the ones before less 2048 free and 2048 more in use, and after,
running and recounted from the bitmap, exactly the ones before. It
prints:

`BISMUTH KERNEL LEAK TEST frames=2048 before=52417 during=50369 after=52417 in-use=9 recount=52417`

with the free frames before, with the frames allocated, after and
recounted, and the frames in use after, which the boot test holds to the
`FRAMES` line: the block's frames and the four table frames the switch
and the device mapping took (`FRAMES` said `free=52421 in-use=5` on that
boot). It runs on every boot rather than in a scenario of its
own: its cost does not grow with memory (2048 frames whatever the
machine), it needs no kernel file of its own, it runs on both machines in
each of the four scenarios that end normally, and the tracker is the
newest code there is. It leaves every count as it found it; the frames it
wrote are free memory, nobody's. When the kernel has real work to do on a
boot, it can move behind a test feature.

**What it costs a boot.** Setting up the tracker and the leak test
together made a 256 MiB boot of the debug kernel under QEMU without
acceleration about 0.4 s longer (1.5 s to 1.9 s) and a 5 GiB one about
2 s longer (about 2 s to 4.1 s), on the development machine. What grows
with memory is the setup: the tracker clears the bitmap and adds each
range a frame at a time, twice over, 1.3 million frames with 5 GiB. The
two parts were not timed apart.

**The proof's page.** The proof of the map writes to the last page of the
highest usable region and puts back what was there, before the tracker
exists. The tracker is built after, so the two cannot disagree: when the
tracker hands that page out, the proof is long over.

**When it goes wrong.** Each way is its own line and stops the kernel
with its failure code. `BISMUTH KERNEL FRAMES ERROR: ` and: `the hand-off
lists more regions than the kernel copies (256): <n>`, `the regions are
out of order at <address>`, `no usable memory at or above 1 MiB`, `no
usable range holds the copy of the regions and the bitmap, pages: <n>`,
`the block is not usable memory at <address>` (the lend refused it), `the
tracker refused the range at <address>`, `the block's frame was not
handed out at <address>`, `the counts are not the ones expected`, `the
recount differs from the counts`. `BISMUTH KERNEL LEAK TEST ERROR: ` and:
`no free frame after <n>`, `a frame may not be written at <address>`, `a
frame did not read back at <address>`, `freeing a frame was refused at
<address>`, `the frames do not link back at <address>`, `the counts with
the frames allocated are wrong`, `the counts after freeing differ from
before`, `the recount differs from the counts`. The `frames-no-room`
scenario shows one: its kernel cuts every usable region to 4 pages before
planning, so no range holds the 5-page block.

**What is not compared.** The boot stage's `usable=` and the kernel's
`MEMORY` line already agree on the usable pages, the one kind the tracker
uses, and the `FRAMES` line is held to them too. Other kinds are not
compared between the boot stage and the kernel: the boot stage prints no
total for them, and its setting aside turns loader pages into the
kernel's, so those two totals differ by design. A dropped firmware
descriptor of another kind would still go unnoticed. The hand-off
window's length is the same constant in both (`HANDOFF_PAGES` in
`elf/src/place.rs`), so it cannot drift.

## The kernel's own address tables

Until here the kernel runs on the top-level table the boot stage built,
which is a copy of the firmware's: everything the firmware mapped in the
lower half is still mapped (`docs/boot.md`, "Address tables"). Once its
free memory is tracked, the kernel builds a top-level table of its own
and switches to it, so that nothing of the firmware's is mapped any more
and the lower half is free for programs. The decisions are in
`kernel/src/space.rs`, which has no hardware code and is tested through
`xtask`; `switch` in `kernel/src/main.rs` makes the reads and the switch.

**The kernel's half.** One top-level entry covers 512 GiB. What the
kernel's own table holds under each:

| Top-level entry | Addresses | What is there | Built by | What may change |
|---|---|---|---|---|
| 0 to 255 | `0x0000_0000_0000_0000` to `0x0000_7FFF_FFFF_FFFF` | Nothing: the lower half, for programs | Nobody: the kernel's table leaves them empty | Programs' mappings, later |
| 256 | `0xFFFF_8000_0000_0000` to `0xFFFF_807F_FFFF_FFFF` | The map of physical memory, 2 MiB pages | The boot stage; the kernel keeps its lower tables as they are | Nothing today; hardening it (issue 77) may split blocks into 4 KiB pages |
| 257 | `0xFFFF_8080_0000_0000` to `0xFFFF_80FF_FFFF_FFFF` | The device area: devices' registers, uncached | The kernel, from its frame tracker | Grows upward, one mapping at a time; nothing is ever unmapped or handed out twice |
| 258 to 510 | `0xFFFF_8100_0000_0000` to `0xFFFF_FF7F_FFFF_FFFF` | Nothing | Nobody | Free for later parts of the kernel |
| 511 | `0xFFFF_FF80_0000_0000` to the top | The kernel's image at `0xFFFF_FFFF_8000_0000`, its stack, guard page and the hand-off window below it | The boot stage; the kernel keeps its lower tables as they are | Nothing |

The device area takes entry 257 because it is the next one after the
map, so the two blocks of the kernel's half that hold physical addresses
sit together at its start, far from the kernel's image at the top; 512
GiB is far more than the registers a machine's drivers map (QEMU's PCI
Express configuration window, the largest a driver here will want soon,
is 256 MiB), so the area can be handed out upward and never reused
without running short for a long while. It is apart from the map, so a device's bytes never share
the map's write-back pages. (The `moved-physical-map` scenario's boot
stage moves the map's base under 257; that kernel faults on its first
read through the map, long before anything is mapped there, and the
switch would refuse such a base: it requires the map at entry 256.)

**What the switch keeps and what it drops.** The kernel reads the boot
stage's top-level table (the one in CR3) through the map and keeps
exactly two entries, 256 and 511, as they are: they point at the boot
stage's lower tables, in frames the hand-off lists as the kernel's.
Every other present entry of the lower half is dropped; under QEMU two
are, the firmware's (`dropped=` on the line; how many depends on the
firmware build). A present entry of the kernel's half other than 256 and
511 is refused, not dropped: the layout puts nothing there, so one would
be a mistake of the boot stage's. The new table is one
frame from the tracker, written whole: the two entries and 510 zeros,
since a frame comes out of the tracker as its last user left it. No
lower table is copied: the kernel's code, stack, window and map stay on
the very tables the processor used a moment before.

**Before the switch** the kernel checks that nothing it still needs is in
the lower half. It looks up 35 addresses under the boot stage's table:
its code; each page of its stack, and the guard page below, which must
stay missing; each page of the hand-off window; the bases of the segment
table and the interrupt table as the processor holds them (`sgdt`,
`sidt`); the task state segment and the last eight bytes of each of the
three emergency stacks; and through the map, physical address 0, the
last page below the reach and the frame tracker's block. Each must be
mapped, but the guard page, and each it needs must lie under entry 256 or
511. They do: the descriptor tables, the task state segment and the
emergency stacks are statics in the kernel's writable segment, which the
kernel itself set up (`takeover`), and the serial port the fault report
writes to is reached through I/O ports, not memory. Had the interrupt
table or the segment table been in the lower half, the first fault after
the switch would have been undeliverable, and the processor would have
reset (a triple fault): delivering any interrupt or exception reads the
gate from the interrupt table and the descriptor of the gate's code
segment from the segment table. The task state segment is read only
when the stack is switched: here, for the faults whose gates name an
emergency stack (double fault, non-maskable interrupt, machine check),
since nothing yet runs in ring 3. An ordinary page fault in ring 0,
whose gate names no stack, does not read it, so a task state segment in
the lower half would have broken only those three. This rests on the
SDM's description of interrupt delivery in 64-bit mode (vol. 3A, chapter
"Interrupt and Exception Handling", sections "64-Bit Mode IDT", "Stack
Switching in IA-32e Mode" and "Interrupt Stack Table"), not on a test
that moves the tables. The fault scenarios below, which now all fault
after the switch, show the reports still come.

**The switch** is one write to CR3 (Intel SDM vol. 3A ch. 4, "4-Level
Paging and 5-Level Paging", the table "Use of CR3 with 4-Level Paging and
5-Level Paging and CR4.PCIDE = 0") with the new table's address and the
write-through and cache-disable bits clear, then `CR4.PGE` flipped and
put back. Writing CR3 empties the processor's cached translations except
global ones (SDM vol. 3A ch. 4, "Operations that Invalidate TLBs and
Paging-Structure Caches"). The boot stage writes no global page: the
`paging` library never sets the global bit, 8, and the kernel's walk of
the map refuses it. The firmware's own lower-half entries could have it,
though, if the firmware turned `CR4.PGE` on, and a cached global
translation would outlive the switch; a write to CR4 that changes `PGE`
empties every cached translation, global ones included (same section),
so the kernel makes two, whatever `PGE` was.

**After the switch** it reads CR3, which must hold the new table; looks
the 35 addresses up again, now under the new table, and each must lead
to the same physical address with the same permissions as before, or be
missing on both sides (the guard page); and reads the new table through
the map: every lower-half entry must be empty (zero) and in the kernel's
half only entries 256 and 511 present, as written but for the accessed
bit the processor may set. Then it prints:

`BISMUTH KERNEL ADDRESS SPACE root=0x105000 dropped=2 checked=35 frames=1`

the new table's physical address (the first free frame after the block:
`0x171000` with 5 GiB), the boot stage's lower-half entries dropped
(none of its half is: one would have been refused), the addresses
compared, and the frames taken. Anything wrong prints `BISMUTH KERNEL
ADDRESS SPACE ERROR: ` and one of: `the map of physical memory is not at
top-level entry 256 but at <address>`, `the boot stage's top-level table
has no entry <index>` (256 or 511), `the boot stage's top-level table has
an entry in the kernel's half besides 256 and 511: <index>`, `before the
switch the lookup is not what it must be at <address>`, `something the kernel needs is outside the
entries it keeps at <address>`, `no free frame for the top-level table`,
`the table's frame may not be written at <address>`, `CR3 does not hold
the kernel's table at <address>`, `after the switch the lookup differs at
<address>`, `a lower-half top-level entry is not empty: <index>`, `a
top-level entry is not what the kernel wrote: <index>`, `a table is
outside the map at <address>`; and the kernel stops with its failure
code. The name is not `TABLES`, which the processor's descriptor tables'
line already uses.

**What becomes of the boot stage's tables.** Its top-level table's frame
is no longer used by anything; it is one of the frames the hand-off lists
as the kernel's, which never go to the tracker, so it stays unreclaimed,
4 KiB, until the kernel reclaims its own boot-time memory, a later task.
The firmware's lower tables, in boot-services memory, are no longer
reachable from CR3 either; boot-services memory is free to reclaim from
here, but the kernel does not reclaim it yet (and the tracker does not
cover all of it: issue 77).

**Where it sits in the order.** The proof of the map, the ACPI reading
and the tracker come first: the switch needs the map proved (it reads
the tables through it) and a frame from the tracker, and the tracker's
block and the copy of the regions are reached through the map with
`'static` lifetimes, which hold only while the map stays where it is. The
switch keeps entry 256, and with it every address of the map, exactly
where it was: one of the 35 addresses compared is the block's. The
device mapping comes next, under the new table, then the leak test, so
its counts include the table frames, then the walk of the PCI buses
(below), then the deliberate faults, so they run on the kernel's own
table.

**The kernel's tables in memory.** The `paging` library asks for a table
as `&mut [u64; 512]`. `physical::OwnTables` gives it frames from the
tracker and lends each table through the map, as words of usable memory
(`Physical::usable_words`, which refuses anything not usable inside the
reach; it never lends the tracker's block). That is sound because every
table it is asked for is either a frame just taken from the tracker or
a table of the kernel's own tree (its top-level table, or a table under
the device area's entry) that the tracker handed to the kernel for good
and nothing else lends or references; and the trait's `&mut self` means
only one is lent at a time. It has two `unsafe`s: the contract of
`OwnTables::new`, which the two callers state, and the block in
`OwnTables::table` that calls `Physical::usable_words` to lend a table,
sound by that contract. The processor reads the
tables in use and may set the accessed and dirty bits of their present
entries meanwhile; the library only reads entries and writes ones that
are not present, which the processor never writes. A table that may not
be lent reads as an empty scratch table whose writes go nowhere, and the
refusal is reported after the mapping (`the table's frame may not be
written`, `a table may not be written`).

## Device memory

Device registers are not memory and are deliberately left out of the
map. `device::map` (`kernel/src/device.rs`) maps a physical range into
the device area: the range is rounded out to whole pages and refused,
before anything changes, if it is empty, if its end rounded up wraps
past the top of the address range, if it reaches past 2^52, if it
overlaps a region of a kind the map covers (`Kind::in_physical_map`), if
it shares a 2 MiB block below the reach with such a region (the map
maps that block whole, write-back, so a second, uncached mapping would
give the same bytes two memory types, which the SDM advises against:
vol. 3A, chapter "Memory Cache Control", "Programming the PAT"), or if
it does not fit what is left of the device area (`space::plan`). An
accepted range's addresses are handed out at once, upward, and never
again, even if the mapping then fails part way. Its tables come from the
tracker, zeroed by the library; its pages are readable and writable,
never executable, and uncached; it returns the address of the first
byte asked for. Nothing is unmapped, in this task or the device area's
design: a device's mapping lasts as long as the kernel. No translation
needs flushing: every entry written was not present, and the processor
caches no translation from an entry that is not present (SDM vol. 3A
ch. 4, "Invalidation of TLBs and Paging-Structure Caches", "Optional
Invalidation").

**Uncached.** A 4 KiB page's entry picks its memory type with three
bits, write-through (PWT, bit 3), cache-disable (PCD, bit 4) and PAT
(bit 7) (SDM vol. 3A ch. 4, the table "Format of a Page-Table Entry that
Maps a 4-KByte Page"), as an index, PAT × 4 + PCD × 2 + PWT, into the
eight entries of the page attribute table, the `IA32_PAT` register (vol.
3A, "Memory Cache Control", "Selecting a Memory Type from the PAT").
The `paging` library's uncached choice sets PWT and PCD and leaves PAT
clear: entry 3, which the processor starts with as UC, strong uncached,
which a range register cannot make cached ("Memory Cache Control", the
table of effective memory types). Firmware may reprogram the table, so
before mapping, the kernel reads `IA32_PAT` (MSR 277h) and refuses with
`the page attribute table does not make entry 3 uncached: <value>`
unless entry 3's type is 0, UC. QEMU's is as the processor starts:
`0x7040600070406` (WB, WT, UC-, UC, twice). A frame buffer wants
write-combining, which no entry of that table holds as it starts:
reprogramming it is a later task, and so is mapping with the PAT bit.
After mapping, the kernel looks every page up again from CR3 with
`bismuth_paging::translate_caching`, and each must lead to its own
physical page, readable, writable, not executable, uncached.

**The register access.** Touching a device's registers is `unsafe` by
nature: a read may change the device's state. `device::Registers`, which
only `device::map` makes, is the kernel's one way to do it: `read_u32`
makes one aligned volatile 32-bit load, and its contract is that the four
bytes are a register that may be read whole and that the read has no
effect the caller has not accounted for. Before it loads, it refuses
(`space::register_at`, tested on the development machine) unless the four
bytes lie wholly inside the bytes the mapping was asked for, not merely
inside the pages mapped around them, and unless the address of the load
itself is a multiple of 4. `device::map` accepts a range starting on any
byte, so an offset that is a multiple of 4 does not make an aligned
address; an unaligned load would break `read_volatile`'s rule (in a debug
build the kernel panics, in a release build it is undefined behaviour).
There is no write yet; nothing needs one.

**The first mapping, and its line.** The kernel maps the local interrupt
controller, at the address the ACPI line gives (`0xfee00000` under
QEMU), one page, the 4 KiB its registers take, and reads its version
register at offset 0x30, which is read-only and changes nothing when
read (SDM vol. 3A, "Local APIC Version Register"). It does not program
the controller; that is issue 59. The MADT always gives an address (its
32-bit field is not optional), and an ACPI error stops the kernel before
this, so there is always one to map; one in covered memory would be
refused with its own line. It prints:

`BISMUTH KERNEL DEVICE lapic=0xfee00000 at=0xffff808000000000 register=0x50014 version=0x14 entries=6 pat=0x7040600070406 frames=3 in-use=9`

the controller's address and where it is mapped, the register as read,
its version (bits 7:0) and its number of local vector table entries
(bits 23:16, plus one) as the `bismuth-apic` library reads them, the page
attribute table, the frames the mapping took (a directory-pointer table,
a directory and a last-level table under the empty entry 257) and the
frames now in use: the block and every table frame. QEMU's controller
read `0x50014`. A failure prints `BISMUTH KERNEL DEVICE ERROR: ` and one
of: `the range is empty at <address>`, `the range wraps past the top at
<address>`, `the range reaches past 2^52 from <address>`, `the range
overlaps memory the map covers at <address>`, `the range shares a 2 MiB
block the map maps at <address>`, `the range does not fit what is left
of the device area, pages: <n>`, `no free frame for a table`, `a table
may not be written at <address>`, `the table builder refused the mapping
at <address>`, `the page is not mapped as it should be at <address>`,
`the page attribute table does not make entry 3 uncached: <value>`, `the
register may not be read at <offset>`, `the register is not 4-byte
aligned at <address>`; and the kernel stops. The
refusals of ranges, those two among them, are tested on the development
machine (`kernel/src/space.rs`), not booted: QEMU's tables give no range
that would meet them.

**The accounting.** The tracker's in-use frames after the device mapping
are the block plus exactly the table frames the kernel took: one for its
top-level table and three for the device mapping. The `DEVICE` line's
`in-use=` must be the `FRAMES` line's plus four, and the leak test,
which runs after, must find the free frames the `FRAMES` line gave less
those four, before and after, and the same in use (`docs/boot.md`, "How
it is tested").

**Where the rules come from.** Intel SDM vol. 3A: ch. 4, "4-Level Paging
and 5-Level Paging" for the entry formats, the use of CR3 and the bits
of a 4 KiB page's entry (PWT 3, PCD 4, PAT 7, global 8, execute-disable
63), and that a reserved bit set in an entry makes any access through it
a page fault with the reserved-bit flag in its error code ("Page-Fault
Exceptions"); ch. 4, "Invalidation of TLBs and Paging-Structure Caches"
for what a CR3 write and a change of `CR4.PGE` empty, and that an entry
going from not present to present needs no invalidation; "Control
Registers" for `CR4.PGE` (bit 7); "Memory Cache Control" for the page
attribute table's index, its value at reset, its memory-type encodings
(UC 0, WC 1, WT 4, WP 5, WB 6, UC- 7), the effective type when the
table and a range register disagree, and the advice against mapping the
same memory with two types; vol. 2B for `SGDT`, `SIDT` and `RDMSR`; vol.
4 for `IA32_PAT`'s number, 277h; and vol. 3A, "Local APIC Version
Register" and "Local APIC Register Address Map" for the controller.

## The PCI buses

Once the leak test has its counts, the kernel finds the devices on the
PCI buses and prints one line for each function it finds. It only reads:
it sizes no address register (that needs writes, and belongs with the
first driver), enables nothing and writes no register, the command
register included. What is walked, what is checked and what the lines
say is decided in `kernel/src/pci.rs`, which has no hardware code and is
tested through `xtask`; `kernel/src/ecam.rs` gives it the mappings and
the reads, and `kernel_main` calls it once, after the leak test and
before the deliberate faults. Every byte of the MCFG and of the headers
is decoded by the `bismuth-pci` library.

**Configuration space.** Each function of a PCI device has 256 bytes of
registers, the first 64 the *header* (PCI Local Bus Specification 3.0,
"Configuration Space Organization"), 4 KiB on PCI Express. The enhanced
configuration access mechanism, ECAM (PCI Express Base Specification,
"PCI Express Enhanced Configuration Access Mechanism (ECAM)"), puts all
of it in memory: function *f* of device *d* on bus *b* is at the
window's base plus *b* in bits 27:20, *d* in bits 19:15 and *f* in bits
14:12. A bus is 32 devices of 8 functions, 1 MiB; a segment's 256 buses
256 MiB. The window is given by the ACPI table MCFG (PCI Firmware
Specification 3.0, "MCFG Table Description"): one 16-byte entry per
range of buses, with the base address, the segment group, and the first
and last bus. The base is bus 0's even when the entry starts at a later
bus.

**Finding the MCFG.** `acpi::find` reads the root pointer and the table
of tables again, as `acpi::read` does (the same checked reads: only ACPI
memory inside the reach), then each listed table's header until one has
the signature `MCFG`, and lends that table whole, exactly its stated
length; a listed table that may not be read before it stops the search.
QEMU's is the fourth table the XSDT lists, after the FACP, the MADT and
the HPET, at `0xf776000` in the capture `acpi/tests/data/qemu-q35.md`
describes, on which `acpi::find` is tested. No MCFG is not an error: the kernel prints
`BISMUTH KERNEL PCI NO MCFG`, then the walk's line with nothing walked,
and carries on. The library checks the table (its checksum, its
signature, a whole number of entries) and the kernel prints a line for
each entry before walking any:

`BISMUTH KERNEL PCI ECAM segment=0000 base=0xe0000000 buses=00-ff`

**What is mapped.** Configuration space is device memory, so it is
mapped with `device::map`, uncached. A whole window can be 256 MiB,
256 MiB of the device area for good and its table frames: mapped
straight after the local interrupt controller's page, 128 last-level
tables (one per 2 MiB; the first 2 MiB's table is the controller's) and
no directory, as the test of `pci::table_frames` counts; at most 129
last-level tables and two directories wherever it starts. QEMU's machine
has one bus in use. So the kernel maps one bus at a time, 1 MiB, 256
pages, and only the buses it walks. Each entry's whole window is
first held to `space::plan`'s rules without mapping anything (not in or
beside memory the map covers, not past 2^52, fitting the device area),
so a bad entry is refused before any of it is mapped; each bus is then
mapped with the same checks and every one of its pages looked up again
from CR3, uncached, writable, not executable, as for the local interrupt
controller. The device area never gives addresses back, so a walk takes
1 MiB of it per bus walked for as long as the kernel runs: 1 MiB on
QEMU's default machine, 3 MiB in the `pci-bridge` scenario, at most
256 MiB a segment. Its table frames: the device area is handed out
upward from its start and nothing is mapped past the last mapping, so a
mapping takes one last-level table for each 2 MiB, one directory for
each 1 GiB and one directory-pointer table for each 512 GiB it touches
that the mappings before it did not (`pci::table_frames`, tested against
the `paging` library's own count). The local interrupt controller's
page leaves the device area's first last-level table with 511 pages
free; bus 0's 256 pages fit in it, so the walk of QEMU's machine takes
no frame, and every second bus after needs one more. The kernel checks
that each bus's mapping took exactly the frames planned, and the walk's
line gives them and the frames in use after it, which the boot test
holds to the leak test's: the block, the four table frames before, and
these.

**The walk.** For each entry in table order, the kernel first checks
that its buses do not end before they start, that its window fits in 64
bits and that it shares no bus with an earlier entry of the same
segment (two entries that share only one bus, either way round, are
refused; two that meet without sharing one are not). Then it walks its
buses upward from its first bus, which is walked whatever else is
found. For each bus it maps it, then reads function 0 of each of the 32
devices. The first register, which holds the vendor ID, is read first:
a vendor ID of `0xFFFF` is what a read of an absent function returns
(PCI Local Bus Specification, "Device Identification"), so a function
that answers all ones there is nothing there, not an error, and its
other fifteen registers are not read. A function that is there is read
whole, its 64-byte header, sixteen aligned 32-bit reads. On QEMU's
default machine that is 114 reads (32 first registers of function 0,
seven of functions 1 to 7 of device 0x1f, and fifteen more for each of
the five functions found), where reading all sixteen of every function
tried took 624. Functions 1 to 7 are read only when function 0's header
type has the multi-function bit, bit 7 ("Header Type"). A function whose
header type is 1 is a PCI-to-PCI bridge (PCI-to-PCI Bridge Architecture
Specification 1.2, "Configuration Space Header Format": primary bus at
0x18, secondary at 0x19, subordinate at 0x1A), whatever its class; its
secondary bus is marked to be walked. A bus is walked only if it is the
entry's first or a bridge found before named it as its secondary bus.
The buses between a bridge's secondary and subordinate bus are reached
through the bridges on its secondary bus, which name them in turn, not
walked for themselves.

**Other host bridges.** A bus no bridge names is not necessarily empty:
a machine may have more than one host bridge, each the root of buses of
its own inside the same MCFG entry. QEMU's `pxb-pcie` device is one: with
`bus_nr=0x80` it appears on bus 0 as a host bridge (`1b36:000b`, class
06 00) and roots bus 0x80, where a root port can lead to bus 0x81; no
bridge on bus 0 names either bus. Which buses each host bridge roots is
written in the firmware's ACPI namespace (each root bridge's `_BBN` and
bus range), which the kernel cannot read yet. Until it can, the kernel
does not walk those buses, and says so: for every host bridge (base
class 06, subclass 00) on an entry's first bus after the first one
there, it prints, after that function's own line,

`BISMUTH KERNEL PCI HOST 0000:00:09.0 is another host bridge; any buses it roots are not walked`

and counts it on the walk's line (`hosts=`). On some machines several
functions on bus 0 have class 06 00 and root nothing; the line says
which functions they are, not that buses were missed.

Probing was tried and measured first, and is not in the kernel: mapping
every bus of the entry the walk did not reach and reading the vendor ID
of function 0 of each of its 32 devices (32 reads a bus), walking any
bus where something answered as a further root. On QEMU's default
machine, one 256-bus entry, that is 255 buses probed: 255 MiB more of
the device area, never given back; 128 table frames (one per two buses);
8,160 more reads; and, in the debug kernel under QEMU, about 65 seconds
with every page of each bus looked up again, about 1.0 seconds with only
each bus's first and last page looked up, and about 0.57 seconds with no
lookup at all (2.2 ms a bus for the mapping itself, from the line before
the walk to the walk's line, three boots each). That is more than a few
hundred milliseconds even without the lookups, so the kernel names the
other host bridges instead. A full 256-bus entry is the case QEMU's
machine already is; an entry of fewer buses costs in proportion.

**Why the walk cannot hang.** A bridge must name buses behind it inside
its entry: its own bus below its secondary bus, the secondary bus at or
below the subordinate one, and the subordinate one at or below the
entry's last bus and the last bus of the bridge that leads to its own
bus. Firmware numbers buses depth first, so a bridge's secondary bus is
always above its own; a loop in the numbering breaks that and is not
followed. Since every bus marked lies above the bus being walked, one
pass upward over at most 256 buses walks each marked bus exactly once.
The set of buses marked is 256 bits, with the last bus each may lead to,
256 bytes; a bus named by two bridges is followed through the first
only.

**One odd function does not stop the walk.** A function the walk will
not follow is printed with what could be read of it, its line as below
and then ` skipped: ` and why; nothing behind it is walked, the walk
carries on, and it is counted on the walk's line (`skipped=`). Five
things make a function skipped, each tested on the development machine
with the fake configuration space:

- `the bridge's buses are not set up`: a bridge whose secondary and
  subordinate buses are both 0, as firmware leaves a bridge it did not
  configure;
- `the bridge's buses are not behind it inside its entry`: its
  secondary bus not above its own, its subordinate below its secondary,
  or past the entry's last bus;
- `the bridge's buses reach past its parent's last, <bb>`: its
  subordinate bus past the last bus of the bridge that leads to its own
  bus;
- `an earlier bridge named its secondary bus`;
- `a 64-bit address register in its last slot, <n>` (or `address
  registers the reader refuses`): the reader refused its address
  registers, which are then not listed.

For example:

`BISMUTH KERNEL PCI 0000:01:00.0 vendor=0x1b36 device=0x000c class=0x060400 header=0x01 secondary=00 subordinate=00 skipped: the bridge's buses are not set up`

QEMU's machines give none, and the boot test expects `skipped=0` on
every one.

**The lines.** One per function, as found:

`BISMUTH KERNEL PCI 0000:00:1f.2 vendor=0x8086 device=0x2922 class=0x010601 header=0x80 bar4=io:0x6040 bar5=m32:0x81010000`

- where it is, `segment:bus:device.function` in hexadecimal, the usual
  notation;
- the vendor and device IDs;
- the class code: base class, subclass and programming interface,
  `0x010601` here a SATA controller with the AHCI interface;
- the header type register as read, `0x80` here: bits 6:0 its layout,
  0 here, and bit 7 the multi-function bit. That bit means something in
  function 0's register only, where it says the device has functions
  other than 0, and that is the only place the walk reads it ("Header
  Type"); in another function it is whatever the device puts there. On
  QEMU's machine 1f.2 and 1f.3 read `0x80`, like their function 0, but a
  device's function 3 has been seen reading `0x00` while its function 0
  read `0x80`;
- for a bridge, `secondary=<bb> subordinate=<bb>`;
- each address register that reads as other than zero, as the firmware
  left it (PCI Local Bus Specification, "Base Addresses"): `bar<n>=` its
  slot, then `io`, `m32` or `m64`, with `p` for a prefetchable memory
  register, or `mres1` or `mres3` for a memory one of a reserved width,
  then its address. A 64-bit register takes the next slot as its high
  half, so that slot is not listed. Registers are not sized, so the line
  gives no sizes; a register that reads as zero is either not
  implemented or not set up, and is not listed.

Then one line for the walk:

`BISMUTH KERNEL PCI WALK entries=1 buses=1 functions=5 skipped=0 hosts=0 frames=0 in-use=9 stack=15448`

the entries walked, the buses mapped and read, the functions found and
followed, the functions skipped, the other host bridges named, the
table frames the buses took, the frames the tracker has in use after the
walk, and how deep below the stack's top the search for the MCFG and
the walk took the stack, measured as for the proof of the map. On QEMU's
default machine the walk finds what its monitor lists (`info pci`): the
host bridge (`0000:00:00.0`, `8086:29c0`), the display adapter
(`00:01.0`, `1234:1111`), and the LPC bridge (`00:1f.0`, `8086:2918`)
with its SATA (`00:1f.2`, `8086:2922`) and SMBus (`00:1f.3`,
`8086:2930`) functions (`docs/boot.md`, "How it is tested", gives all
five lines). The longest line the walk can make is 224 bytes: the 86
every function's line starts with (prefix, place, IDs, class and header
type) and six prefetchable memory registers of a reserved width, 23
bytes each (` bar5=mres3p:0xfffffff0`); a bridge's line with its buses,
two registers and the longest reason it is skipped is shorter, and so
are the other lines. A test builds every combination of the longest form
of each kind of register in each slot and finds that maximum; the
kernel's lines hold 256 (`acpi::Line`).

**The stack.** The walk keeps one function's 64-byte header and a few
lines of 256 bytes, the 256-bit set of buses reached with the last bus
each may lead to (256 bytes); no table of what was found is kept, each
function is printed as it is read. The deepest part was the mapping of
a bus: `Ecam::map_bus` held both the table builder's reader
(`physical::OwnTables`) and the lookup's (`physical::Tables`), each with
a 4 KiB buffer, about 9 KiB of frame, and called the builder's
constructor, about 4 KiB more, from inside it. The two steps are now
functions of their own, never inlined, so only one reader is on the
stack at a time. The stack figure on the walk's line went from 19,080
bytes (19,416 with the bus limits added) to 15,448 in the debug kernel
on every scenario the boot test walks in, 15,464 in the
`fault-read-hole` kernel (an earlier review measured 14,744 for the
old code with the pages' lookups taken out, the lookup's reader with
them). It includes the frame of `kernel_main` and the
mapping's own depth. The boot test allows up to 32,768, so a walk that
grows much deeper fails there with half the stack free.

**When it goes wrong.** What is about one function is skipped, as
above. What is not stops the kernel: each is its own line, `BISMUTH
KERNEL PCI ERROR: ` and then: what the ACPI reading refused while looking for the
MCFG, in its own words (for example `the MCFG at 0xf776000 is not in
ACPI memory`); `the MCFG at <address> ` and `fails its checksum` (or
another refusal of its table), `has the wrong signature`, `is shorter
than its reserved bytes` or `is not a whole number of entries`; `the
MCFG's entry <n> ends before it starts: buses <bb>-<bb>`, `... has a
window past 2^64 from <address>`, `... shares buses with an earlier
entry of segment <ssss>`, `... may not be mapped: ` and the device
area's reason (for example `the range overlaps memory the map covers at
<address>`, `the range shares a 2 MiB block the map maps at <address>`
or `the range does not fit what is left of the device area, pages:
<n>`); `bus <ssss:bb> may not be mapped: ` and the device area's reason
(`no free frame for a table` among them); `bus <ssss:bb> took <n> table
frames, not the <n> planned`; `the function at <ssss:bb:dd.f> may not
be read: ` and the register's refusal, which is about the kernel's own
offsets into the mapping, not the function. The kernel then stops with
its failure code, as for its other steps: a malformed MCFG, a window
that may not be mapped, a mapping that fails or takes other frames than
planned leave no sound ground for the drivers that will use the walk.
Every one is tested on the development machine; QEMU's machines give
none.

**A machine without an MCFG.** QEMU's `-machine pc` (the i440FX
chipset) has no MCFG, and the kernel prints `BISMUTH KERNEL PCI NO MCFG`
and a walk's line with nothing walked. Such a machine still has a PCI
bus: its configuration space is reached through the I/O ports `0xCF8`
and `0xCFC` (PCI Local Bus Specification, "Configuration Mechanism #1"),
which the kernel does not use.

**Where the rules come from.** PCI Firmware Specification 3.0, "MCFG
Table Description", for the MCFG's layout and that its base is bus 0's;
PCI Express Base Specification, "PCI Express Enhanced Configuration
Access Mechanism (ECAM)", for where each function's 4 KiB lie; PCI Local
Bus Specification 3.0, chapter 6, "Configuration Space": "Configuration
Space Organization" for the 64-byte header, "Device Identification" for
the vendor ID of `0xFFFF` a read of an absent function returns, "Header
Type" for the multi-function bit and the layout, "Base Addresses" for
the address registers, and "Device Status" for the status bits, which
are cleared by writing ones, not by reading; the same specification's
appendix D, "Class Codes", for the host bridge's class 06 00, and
chapter 3, "Configuration Mechanism #1", for the I/O ports a machine
without an MCFG is reached through; the PCI-to-PCI Bridge
Architecture Specification 1.2, "Configuration Space Header Format", for
the bridge's bus numbers. That a bridge's secondary bus lies above its
own is how firmware numbers buses, depth first, not a rule found in
those documents; the kernel makes it its rule. That a read of an absent
function on PCI Express may also set error status bits for the
unsupported request is from the PCI Express Base Specification's
completion rules, not checked section by section.

## The fault scenarios

The boot test builds one more kernel file per deliberate fault, each with
one of the kernel's `fault-*` features (`kernel/src/deliberate.rs`). Each
boots like the normal kernel up to `BISMUTH KERNEL TABLES OK` and then,
on its own descriptor tables, reads the hand-off structure and prints its
`MEMORY` line (`docs/boot.md`), proves the map of physical memory, reads
the ACPI tables, sets up its free memory, switches to its own address
table, maps the local interrupt controller, runs its leak test and walks
the PCI buses, printing each line, then makes its fault, on its own
address table, and
must print the kernel's own `FAULT` line, never `BISMUTH KERNEL OK`, and
exit with 67. The line's vector, name and error code must be
exact; RIP, RSP and CR2 must lie in the ranges given, worked out from the
same kernel file. "Code", "read-only" and "writable" are the kernel's
segments of those permissions; "stack" is the kernel's 64 KiB stack;
"the map" is the 512 GiB from `0xFFFF_8000_0000_0000`; "lower" is the
pages below 256 MiB as lower-half addresses; "the device page" is the
first page of the device area, `0xFFFF_8080_0000_0000`. All run with
256 MiB but `fault-read-hole`, which runs with 5 GiB, since only then
does QEMU have a 2 MiB block inside the reach that holds no memory.

| Scenario | What the kernel does | Expected | RIP in | RSP in | CR2 in |
|---|---|---|---|---|---|
| `fault-divide` | divides by zero | `vector=0 #DE error=0x0` | code | stack | - |
| `fault-invalid-opcode` | runs `ud2` | `vector=6 #UD error=0x0` | code | stack | - |
| `fault-write-read-only` | writes a byte of its read-only segment | `vector=14 #PF error=0x3` | code | stack | read-only |
| `fault-run-data` | calls a byte of its writable segment | `vector=14 #PF error=0x11` | writable | stack | writable |
| `fault-guard-page` | reads the guard page below its stack | `vector=14 #PF error=0x0` | code | stack | guard page |
| `fault-stack-overflow` | calls itself until the stack runs out | `vector=8 #DF error=0x0` | not checked | guard page or the stack's lowest page | - |
| `fault-last-vector` | raises vector 255 with `int 255` | `vector=255 interrupt error=0x0` | code | stack | - |
| `fault-run-map` | writes `ret` to the free page through the map and calls it there | `vector=14 #PF error=0x11` | the map | stack | the map |
| `fault-read-hole` | reads the first 2 MiB block inside the reach that no covered region of the hand-off touches (with 5 GiB, the one at 2 GiB) | `vector=14 #PF error=0x0` | code | stack | the map |
| `fault-read-lower` | reads the free page's physical address as a lower-half address, which the firmware mapped to itself | `vector=14 #PF error=0x0` | code | stack | lower |
| `fault-run-device` | calls the local interrupt controller's mapping | `vector=14 #PF error=0x11` | the device page | stack | the device page |

**What they prove.** That the kernel's tables are in use, not the
firmware's: the line is the kernel's and no firmware banner appears. That
the stubs and the table agree on error codes, at least for the vectors
used: a wrong one shifts the frame, so the error code or RIP comes out
wrong. And they are the first evidence that the processor enforces the
permissions the boot stage mapped: a write to a read-only page is refused
(page-fault error 0x3: present, write), code in a writable page does not
run (0x11: present, instruction fetch; RIP and CR2 are the address
called), and the guard page is really missing (0x0: not present, read).
The overflow shows a fault on a broken stack is still reported, on the
double fault's own stack: it arrives as a double fault, not a page fault,
because the page fault cannot be delivered on the overflowed stack (its
RSP is in the guard page or just above it, and the manual leaves its RIP
undefined, so it is not checked). `fault-last-vector` shows the table
covers all 256 vectors: with one entry fewer, `int 255` raises a
general-protection fault instead. The last two show the processor holds
the map of physical memory to what the boot stage built: its pages do not
run (0x11, at an address in the map), and a block it leaves out is really
missing (0x0, a read). And every one of them is taken on the kernel's
own address table, so the interrupt table, the task state segment, the
emergency stacks and the stubs are all reached through it: had any of
them been in the lower half, the first fault after the switch would not
have been delivered. The new two show the switch removed the firmware's
mappings (the page the read hits was the firmware's, mapped to itself,
until the switch; QEMU's run printed `cr2=0xfe45000`) and that a device
mapping does not run (0x11 at `0xffff808000000000`, no read of the
controller made).

**What they do not prove.** Only these vectors are raised; the other
stubs are checked only through the shared mask and the table's test. The
non-maskable interrupt and machine check stacks are set up but never used.
Nothing returns from a handler, so nothing shows that a handler could. The
read-only scenario does not show that the kernel's own `CR0.WP` write
matters, since QEMU's firmware already sets it. And QEMU imitates the
processor; a real one could differ in details such as the saved RIP of a
double fault.

## Where the layouts and instructions come from

The tables' layouts are the library's (`descriptors/src/lib.rs`, which cites
its sources); the kernel works none of them out itself. The instructions
are in the Intel 64 and IA-32 Architectures Software Developer's Manual:
volume 2A, "LGDT/LIDT—Load Global/Interrupt Descriptor Table Register",
"LTR—Load Task Register", "LEA—Load Effective Address" and the entries
for `DIV` and `INT n`; volume 2B, "MOV—Move", "MOV—Move to/from Control
Registers", "RET—Return From Procedure", "STR—Store Task Register" and
the entries for `PUSH` and `UD2`, and "STOS/STOSB/STOSW/STOSD/STOSQ—Store
String", "SCAS/SCASB/SCASW/SCASD—Scan String" and
"REP/REPE/REPZ/REPNE/REPNZ—Repeat String Operation Prefix" for the stack
measurement. The frame, error codes and interrupt stacks are volume
3A, chapter "Interrupt and Exception Handling", sections "64-Bit Mode
Stack Frame", "Error Code", "Interrupt Stack Table" and "Exception and
Interrupt Reference" (its entries for the double fault and the page fault
give the error codes above). `CR0.WP`, CR2 and CR3 are volume 3A, chapter
"System Architecture Overview", section "Control Registers"; the address
of the top-level table in CR3 and the entry layouts the map's count reads
are volume 3A, chapter 4, "4-Level Paging and 5-Level Paging". What
the kernel's own address tables and its device mapping rely on is listed
with them, under "Where the rules come from" above. The ACPI
tables' layouts are the `bismuth-acpi` library's (ACPI 6.5, chapter 5,
with the section named at each item in `acpi/src/lib.rs`); the kernel's
reading names the ones it relies on itself (5.2.6 for the header,
5.2.12 for the MADT and its entries, 5.2.12.2 for "online capable",
5.2.12.8 for the address override, 5.2.12.12 for x2APIC entries).
