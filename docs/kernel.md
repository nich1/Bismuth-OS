# How the kernel takes over the processor

The boot stage jumps to the kernel with the firmware's tables still loaded
(`docs/boot.md`, "How the kernel is entered"). The first thing the kernel
does after checking its entry state is replace them with tables of its own,
so that from then on a fault in the kernel is reported by the kernel. This
explains what those tables are, how they are loaded, what happens when the
processor takes a fault, how the kernel reaches physical memory and proves
the map it does that through, how it reads the ACPI tables through it,
how it tracks its free memory and tests that for leaks, and what the
fault scenarios in the boot test show.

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
11,424 bytes (10,720 before the ACPI reading added its locals to
`kernel_main`, 11,280 before the free memory it keeps there, below);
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
reading, even if it is not the MADT. The reading comes after the
deliberate faults, so the fault scenarios do not depend on it.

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

`BISMUTH KERNEL FRAMES covered=64838 held=160 usable=52447 free=52442 in-use=5 bitmap=0x0000000000100000`

and with 5 GiB `covered=1834752 held=160 usable=1297627 free=1297514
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

**The leak test.** Right after the line, the kernel allocates 2048 frames,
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

`BISMUTH KERNEL LEAK TEST frames=2048 before=52442 during=50394 after=52442 in-use=5 recount=52442`

with the free frames before, with the frames allocated, after and
recounted, and the frames in use after, which the boot test holds to the
`FRAMES` line. It runs on every boot rather than in a scenario of its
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

## The fault scenarios

The boot test builds one more kernel file per deliberate fault, each with
one of the kernel's `fault-*` features (`kernel/src/deliberate.rs`). Each
boots like the normal kernel up to `BISMUTH KERNEL TABLES OK` and then,
on its own tables, reads the hand-off structure and prints its `MEMORY`
line (`docs/boot.md`), proves the map of physical memory and prints its
line, then makes its fault, and must print the kernel's own `FAULT` line, never `BISMUTH
KERNEL OK`, and exit with 67. The line's vector, name and error code must be
exact; RIP, RSP and CR2 must lie in the ranges given, worked out from the
same kernel file. "Code", "read-only" and "writable" are the kernel's
segments of those permissions; "stack" is the kernel's 64 KiB stack;
"the map" is the 512 GiB from `0xFFFF_8000_0000_0000`. All run with
256 MiB but the last, which runs with 5 GiB, since only then does QEMU
have a 2 MiB block inside the reach that holds no memory.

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
missing (0x0, a read).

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
are volume 3A, chapter 4, "4-Level Paging and 5-Level Paging". The ACPI
tables' layouts are the `bismuth-acpi` library's (ACPI 6.5, chapter 5,
with the section named at each item in `acpi/src/lib.rs`); the kernel's
reading names the ones it relies on itself (5.2.6 for the header,
5.2.12 for the MADT and its entries, 5.2.12.2 for "online capable",
5.2.12.8 for the address override, 5.2.12.12 for x2APIC entries).
