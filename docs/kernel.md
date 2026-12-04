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
range, how it maps device memory, who owns which interrupt vector, how it
programs the interrupt controllers, calibrates the local timer and takes
its first interrupts, the path an interrupt that returns takes, how it
finds the devices on the PCI buses, how it prints on the screen, and what
the fault scenarios in the boot test show.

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
7. **Read back.** The kernel first reads the installed IDT base with
   `cpu::descriptor_bases` and requires its own static's address. It then
   reads each actual encoded gate from that static, one at a time.
   DPL (descriptor privilege level) controls which privilege levels may
   invoke a gate with a software interrupt. IST (interrupt stack table)
   selects an emergency stack; 0 keeps the normal stack choice. It
   checks type `0xE` for all 256, DPL 3 only for vectors 3 and 4 (0 for
   all others), and IST 1 for vector 8, 2 for vector 2, 3 for vector 18,
   and 0 otherwise. These expectations are written independently of the
   construction's privilege match and emergency-stack table. A wrong
   base is refused before any gate is read; no read uses that base as a
   pointer. This checks the base, not the size limit in the interrupt
   descriptor table register (IDTR).
   The kernel also reads CS, DS, ES, SS, FS, GS and the task
   register and compares them with what it loaded. A missing far return
   would otherwise go unnoticed: everything keeps working on the firmware's
   code segment, since nothing in the kernel reloads CS.
8. **Write protection.** The kernel sets `CR0.WP` (below) and reads it back.

Then it prints `BISMUTH KERNEL TABLES OK` and goes on to read the
hand-off structure the boot stage left it, so that a fault while reading
it is reported by the kernel's own handlers. If anything is wrong it prints
`BISMUTH KERNEL TABLES ERROR:` and the reason instead, for example the
selectors it read back, or the offending IDT vector with its observed
type, DPL and IST, and stops with the kernel's failure code. This is a
check of the installed encoding; it does not execute ring 3, prove the
processor's DPL enforcement or deliver an NMI or machine check.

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
what a reference promises. After loading, software reads only the IDT,
one entry at a time through a raw pointer to the initialized, aligned
static. It has no further software writer, and the processor only reads
it too. The other contents remain for the processor alone.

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
`interrupt` for 32 to 255. `cr2` is printed for page faults only. These
stubs never return, so they save no other registers and run no `iretq`.
Two vectors, the local timer's and the spurious interrupt's, have stubs
of their own that do return ("The interrupt path", below).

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

**Checking table pages before reading.** Both the proof's single-entry
reader and the `paging` library's whole-table reader check each table
page before any raw read. Its address must be aligned to 4 KiB, and the
whole page must lie inside the map's reach and one hand-off region of
kind Usable, Kernel, BootServices or Loader. The proof uses the hand-off's
regions; later lookups use the kernel's copy. A single-entry read also
requires an index below 512. A table in a hole, device memory or another
ineligible kind is refused even when its address is below the reach.
The entry reader returns `Outside`; the proof reports `OutsideMap`.
The whole-table reader clears its scratch copy to an empty table and
remembers the first refusal, so a later lookup cannot reuse old entries
or hide that first failure. No refused table page is read.

**A corrupt map can still fault.** Region eligibility does not establish
that the page is readable at the stated virtual address, that its contents
are a table the processor uses, or that nothing writes it except the
processor setting accessed and dirty bits. Those remain the callers'
obligations. In particular, the first lookup still reads through the map
it is trying to check: the moved-base fault above remains possible, as
does a corrupt mapping of an otherwise eligible table page. The region
guard does not make arbitrary table or mapping corruption safe.

**How deep the stack goes.** The kernel's stack is 64 KiB. Before the
proof the kernel fills the stack below its stack pointer with a marker
(`cpu::mark_stack`, a `rep stosq`), and after it finds the lowest word
that no longer holds the marker (`cpu::stack_used`, a `repe scasq`): the
`stack=` figure is how many bytes below the stack's top that is. Nothing
live can be below the stack pointer when it is filled: the kernel's target
has no red zone, interrupts are off, and the non-maskable interrupt and
the machine check have stacks of their own. The figure includes the
frame of `kernel_main` itself, so it grows with that function's locals
as well as with the proof, and so do the `ACPI`, `TIMER` and `PCI WALK`
figures, measured the same way: whatever `kernel_main` comes to keep
usually moves all four, by about its size or more in the debug build,
and not always by the same amount or all of them (keeping the ACPI
tables moved the proof's figure and the timer's and not the walk's; the
three records took 3,960 bytes and the figures came down by 3,904). It is the same with 256 MiB and with
5 GiB. The `fault-read-hole` and `screen-scroll` kernels are builds of
their own, and their figures differ from the normal kernel's by a few
words: most likely `kernel_main`'s frame, which their features change;
that was not looked into further. Each scenario's
figures are in `snapshots/stack.txt`, which the boot test compares on
every run (`docs/testing.md`, "Stack figures"). The test allows up to
24,576 for the proof, so a change that makes it much deeper fails there
while 40 KiB of the stack are still free. (The write test once kept its 4 KiB of saved words in an array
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
`xtask`. Every byte of them is parsed by the `bismuth-acpi` library, and
the HPET table's and the MCFG's own fields by the `bismuth-timers` and
`bismuth-pci` libraries.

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
table of tables lists them, the header of every listed table. Three
kinds are kept: the MADT, the HPET table (signature `HPET`, IA-PC HPET
1.0a, section 3.2.4), which the timer's calibration uses ("Calibrating
the timer"), and the MCFG, which the walk of the PCI buses uses ("The PCI
buses"). A table of one of those kinds listed before one of its kind has
been accepted is read whole and given to its own reader: the
`bismuth-acpi` library's MADT reader, the `bismuth-timers` library's HPET
table reader, the `bismuth-pci` library's MCFG reader. The first copy of
each kind that its reader accepts is the one kept, already read: the
clock and the walk are handed the reader's result and never read the
bytes again, so nothing later refuses what the reading kept. A later copy
of a kind already kept has only its header read. QEMU lists its HPET
table and MCFG after the MADT, so the reading goes on past it
(`acpi::read_tables`), once, for all three. The reading comes before the
deliberate faults, which now run on the kernel's own address table and
so after the switch; the local interrupt controller's address it gives
is what the kernel maps first.

**What is needed, and what is skipped.** The kernel needs the root
pointer, the table of tables and a MADT: either of the first two that may
not be read or that the reader refuses stops the reading. Any listed
table it cannot use is skipped, and the reading goes on: a header that
may not be read (out of ACPI memory, past the reach, in a block the map
leaves out) or that states a length shorter than a header (zero, for
example), and a MADT, HPET table or MCFG whose stated length runs out of
ACPI memory or that its reader refuses (a failing checksum, say). The
three kinds are treated alike: a skipped copy is as if it were not
listed, and the next copy listed of the same kind is tried instead. So a
damaged MADT listed before a good one no longer stops the kernel: it is
skipped and the good one read. On real firmware some listed tables lie in
reserved memory, which the kernel may not read; nothing ensures the MADT
is not among them ("A known limit", below). A table whose header cannot
be read cannot be told apart, so it may be the MADT; it is skipped like
any other. Only when no listed MADT is accepted does the reading end: if
some MADTs were tried, the error line gives the last one's reason, and
how many were tried when more than one was (`the MADT at <address>
<reason>; MADTs tried: <n>`); if none had a header that could be read, it
says the list has no MADT it could read and how many tables were skipped.
With no HPET table or MCFG accepted the clock falls back to the interval
timer and the PCI buses are not walked; when copies were listed and all
refused, the line that says so gives the last one's reason, as the skip
line words it: `BISMUTH KERNEL CLOCK FALLBACK to the interval timer: ` or
`BISMUTH KERNEL PCI NO MCFG: ` and, for example, `the MCFG at 0xf776000
fails its checksum`. The kernel carries on. That reason is kept with the
reading's result (`acpi::Optional::Refused`), not taken from the skip
lines, so it is there even when the skip line was past the limit below.
An HPET table its reader accepts can still give a base of zero or one off
a 4 KiB boundary, which the clock checks itself: that is the one
`CLOCK FALLBACK` line for a table the reading kept, and a later copy is
not tried for it.

Each skipped table is a line before the `ACPI` line (or its error line),
`BISMUTH KERNEL ACPI SKIPPED entry <n>: ` and the reason as an error line
words it, `<n>` counting the table of tables' entries from 0, for example

`BISMUTH KERNEL ACPI SKIPPED entry 0: the table at 0xa0000 is in memory the map does not cover`

or, for a MADT copy whose checksum fails,

`BISMUTH KERNEL ACPI SKIPPED entry 0: the MADT at 0xf779000 fails its checksum`

A table of tables can list millions of entries, so only the first 8
skipped get a line of their own (`acpi::SKIPS_SHOWN`); if there are more,
one more line, `BISMUTH KERNEL ACPI SKIPPED <n> more`, gives the count of
the rest. Which skips get a line, and that count, are decided by
`acpi::SkipLines`, which the unit tests hold to no line for 0 skips, one
each for 1 and 8, and the count line for 9 and for 10,000. Five
scenarios boot a boot stage built to change the firmware's tables:
`listed-table-skipped` (built with `move-listed-table`, which points the
first entry at 640 KiB) checks the skip line and the counts;
`mcfg-refused` (`damage-mcfg`, which flips a byte of the MCFG so that its
checksum fails) checks the skip line, the `PCI NO MCFG` line with the
reason, a walk of no entries, the NVMe none line and a normal end;
`hpet-refused` (`damage-hpet`, the same for the HPET table, which QEMU
lists third) checks the skip line, the `CLOCK FALLBACK` line with the
same reason after the `IOAPIC` line, the interval timer's `CLOCK` and
`TIMER` lines as on a machine without an HPET, the screen a page sooner
(the HPET is not mapped) and a normal end;
`madt-copy-refused` (`damage-madt-copy`, which writes a copy of the MADT
with a byte flipped over the FACP, the table QEMU lists first) checks that
the damaged copy is skipped and the good MADT after it read, and a normal
end; and `skip-lines-limited` (`unreadable-tables`, which writes a new
table of tables over the FACP, naming 640 KiB nine times and then QEMU's
other five tables, and points the root pointer at it) checks the eight
skip lines for entries 0 to 7, `BISMUTH KERNEL ACPI SKIPPED 1 more`, no
line for entry 8, `listed=14 read=5 skipped=9` and a normal end. QEMU's
own table of tables lists only six tables, so moving its entries could
make at most five unreadable; hence the longer list. Broken on purpose
in a copy, so that the reading printed every skip and no count line,
`skip-lines-limited` failed; and with the call that prints the
`CLOCK FALLBACK` line for refused HPET tables removed, `hpet-refused`
failed; every other scenario passed both times.

**The line.** `BISMUTH KERNEL ACPI processors=<n> more=<n>
lapic=<address> ioapics=<n> ioapic=<address> overrides=<n>
pic=<0 or 1> x2nmis=<n> listed=<n> read=<n> skipped=<n> stack=<bytes>`,
under QEMU with one processor:

`BISMUTH KERNEL ACPI processors=1 more=0 lapic=0xfee00000 ioapics=1 ioapic=0xfec00000 overrides=5 pic=1 x2nmis=0 listed=6 read=6 skipped=0 stack=...`

- `processors`: local APIC entries (type 0) that are enabled, and x2APIC
  entries (type 9) that are enabled and whose ID no local APIC entry
  has, whatever the ID, since firmware may list a processor in both
  forms. Firmware uses the x2APIC entry for IDs of 255 and up, which do
  not fit the older entry. An ID listed twice in the same form is one
  processor, since each processor's local APIC has its own ID: the first
  entry for it decides, and the others are not counted. The count takes
  two passes over the entries with bitmaps on the stack, so its time
  grows with the number of entries, not its square: one of the 256 local
  APIC IDs, and one of the x2APIC IDs below 32,768
  (`acpi::X2APIC_IDS_CHECKED`, 4 KiB). An x2APIC entry with a larger ID
  is counted without the check for a repeat, so firmware that lists such
  an ID twice has it counted twice. Compared pairwise, as before, 16,000
  entries took 24 s on the development machine.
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
- `x2nmis`: how many local x2APIC NMI entries (type 10, section
  5.2.12.13) there are. They are read but not acted on: they name
  processors by the 32-bit UID of their x2APIC entries, and the kernel
  runs its processor in xAPIC mode from its local APIC entry. Once x2APIC
  mode is supported, a processor's UID comes from its x2APIC entry when
  it has one, the type 10 entries with that UID or 0xFFFFFFFF (all) set
  its LINT0 and LINT1 entries as type 4 entries do now, and those are
  written through the x2APIC's model-specific registers.
- `listed`, `read`, `skipped`: how many tables the table of tables lists,
  how many of them were read (their header, and the whole of each MADT,
  HPET table and MCFG given to its reader and accepted) and how many were
  skipped. `listed` is their sum.
- `stack`: how deep below its top the reading took the kernel's stack,
  measured as for the proof of the map and the walk of the PCI buses (the
  stack marked just before, scanned just after), so `kernel_main`'s own
  frame is in it, and 4 KiB of it is the bitmap of x2APIC IDs the
  processor count checks (the figures: `snapshots/stack.txt`).
  The bitmap stays on the stack; what was cut is the reading's own frame,
  which is gone before the count runs (`acpi::keep_tables` is a function
  of its own): when the cut was made, it took the same boot's figure down
  by 704 bytes (a historical figure).
  The boot test holds it to 24 KiB.

Addresses are hexadecimal without leading zeros. This line only reports
what is there; the controllers are programmed from the MADT's own
entries, not from this summary ("The interrupt controllers", below).

**When it goes wrong.** Each way is its own line, `BISMUTH KERNEL ACPI
ERROR: ` and then either `the hand-off gives no root pointer` (the
firmware gave none, or the structure is older than 1.2), or `the <what>
at <address> <problem>`, where `<what>` is `root pointer`, `RSDT`,
`XSDT`, `table` (a listed table, while its header is read), `MADT`, or,
on a skip line and the clock's and the walk's lines only, `HPET table` or
`MCFG`, and
`<problem>` is one of the refusals above (`reaches past the map of
physical memory`, `is in a 2 MiB block the map leaves out`, `is in memory
the map does not cover`, `is not in ACPI memory`), what the reader
refused (`has the wrong signature`, `fails its checksum`, `fails its
extended checksum`, `states a length shorter than its fields`, `states a
length past its bytes`, `names no table of tables`, `is not a whole number
of entries`, `has an entry too short for its type at offset <n>`, `has an
entry running past its end at offset <n>`, `is cut short`, and for an HPET
table `is shorter than its 56 bytes` or `puts the registers outside
memory`, for an MCFG `is shorter than its reserved bytes`, for either `is
refused by the reader` for any other refusal), or `lists no
MADT`, followed by ` it could read; tables skipped: <n>` when some were.
A MADT's line is followed by `; MADTs tried: <n>` when every one of
several listed was refused.
For example `BISMUTH KERNEL ACPI ERROR: the MADT at 0xf778000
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
another kind. A table the kernel does without is then skipped with its
line; the root pointer or the table of tables there is a clean error line
naming it and its address. A MADT there is skipped like any other table,
whether its header or only its whole table cannot be read, and a later
copy is tried; if none is accepted, the error line names the last one
tried and why, or, if no header could be read, says the list has no MADT
it could read and how many tables were skipped. Giving such memory a
mapping of its own, or accepting other kinds, is a later task.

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
with the copy, the plan and a reference to the record of table frames,
which lives in a static, "Records that live for the whole run"), which
lives as long as the kernel because that function never
returns. Later steps, such as the
kernel building its own address tables, borrow it mutably to allocate.
Nothing large is on the stack: the bitmap and the copy are in the block.
It adds its size to the frame of `kernel_main`, so to the `stack=`
figures ("The map of physical memory"). When an
interrupt handler needs to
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
else in the kernel touches and no other slice from it covers.

**Who may use a frame is a type's job.** The library's tracker works on
addresses; the kernel keeps it inside `frames::Frames`, which hands out
a `frames::Frame` for every frame it allocates: the frame's one token,
neither `Copy` nor `Clone`, made nowhere else, and consumed by
`Frames::free`. Lending a frame's memory takes its token: the leak
test's lender (`LeakMemory` in `kernel/src/main.rs`) lends a frame only
for its token, borrowed for as long as the words are, and the kernel's
tables are lent only for frames whose tokens the record of table frames
keeps (below, "The kernel's tables in memory"). A frame given to a
device is lent for its token too, to a `dma::DeviceFrame`, which keeps
it for good and never makes a reference to it while the device may
write it ("Reaching a device", "Memory the controller writes"). The
block's frames are
allocated as addresses while the tracker is built and never get a
token, so nothing lends them again. A token is the frame's only one
only if one tracker covers that memory, so the setup runs once by
construction: `frames::setup` gives its leave, a `frames::Setup`,
the first time and never again (an atomic flag), `track_frames` takes
it before it lends the block, and `frames::build`, the one way to make
a `Frames`, consumes it; a second setup would be refused with its own
line before anything is lent. The token lives in the kernel, not in the
`bismuth-frames` library: what makes it the frame's only one is that
the kernel has one tracker and lends memory only for tokens, which a
library of bitmaps cannot know. The library keeps its addresses and its
refusals (a frame freed that is not in use, a range added twice), which
its own tests hold, and the kernel reports a refused free in its own
words. The block is lent once, for good; the leak test's frames are
lent one at a time, each for its token.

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
the frame. The 2048 tokens are kept with no heap and no stack array, in
the frames themselves (`frames::Chain`): pushing a token writes into the
frame's first word the address of the frame pushed before it, and
popping reads the top frame's link back and makes the token below again
from it. A link read back is data, not a token: memory that does not
read back what was written can hold any address there, the block's, a
table frame's, frame 0's. So the chain also keeps a record of its own,
not in the frames, of the frames it took, as runs of neighbouring frames
(at most 16, `frames::CHAIN_RUNS`; the 2048 frames take four on QEMU's
machines). It fills and then empties: each frame pushed lies above every
one taken before (the tracker hands out the lowest free frame), and none
is pushed once one is popped. So a link names a frame the chain still
holds exactly when it is on a page, below the frame it was read from, and
in the record, and only such a link is followed. Any other is refused
(`the frames do not link back, those left stay in use, at ...`) once the
frame it was read from has been checked and freed: the frames still on
the chain are never lent again and stay in use, a leak the line reports.
A link to a frame further down is followed and skips the frames between;
the chain then ends with frames left, which is refused the same way. The
lender (`LeakMemory` in `main.rs`) also refuses any frame outside what
the tracker covers or in the block (`a frame may not be written at
...`), a last check should a token ever be wrong. No boot reaches that
refusal, so the check is a function of its own, `frames::lendable`,
tested on the development machine at the first and last frame covered
and the frames either side, and the first and last frame of the block
and the frames either side; turned off, or moved one frame at any of
those edges, the tests fail. It counts pages from the start of what is
covered and of the block rather than working out where each ends, so a
plan whose range ends at the top of the address range, which no boot
makes, gets an answer and not an overflow; a test holds it at that edge.
A frame that is not
real memory does not read back; two
addresses that reach the same memory read back as the later one; a
frame handed out twice is refused when the chain is given it the second
time (`the chain cannot keep the frame at ...`). The counts with the frames allocated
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
tracker requires a 4 KiB aligned address at <address>`, `the tracker refused
a range with zero pages at <address>`, `the tracker refused an overflowing
range at <address>`, `the tracker's bitmap is too small at <address>`, `the
address or range is outside the tracker at <address>`, `the range overlaps
usable frames in the tracker at <address>`, `the range contains a frame in
use in the tracker at <address>`, `the frame is not in use in the tracker
at <address>`, `the block's frame was not
handed out at <address>`, `the counts are not the ones expected`, `the
recount differs from the counts`, `the frame tracker is set up already`
(a second setup, refused before anything is lent; no boot reaches it,
the guard is tested on the development machine). `BISMUTH KERNEL LEAK
TEST ERROR: ` and:
`no free frame after <n>`, `a frame may not be written at <address>`, `a
frame did not read back at <address>`, `freeing a frame was refused at
<address>`, `the frames do not link back, those left stay in use, at
<address>`, `the chain cannot keep the frame at <address>`, `the counts with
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

## Records that live for the whole run

Some of what the kernel builds lives as long as it does: the device area
with its record of what it mapped ("Device memory"), the record of the
kernel's table frames ("The kernel's tables in memory", below) and what
the PCI walk keeps for the drivers ("Reaching a device"). They used to
be locals of `kernel_main`, which never returns, so they lived long
enough; but every byte of that function's frame is under every step it
calls, and the three came to about 3.9 KiB of it, which every `stack=`
figure carried. They now live in static memory, each in a
`lend::LendOnce` (`kernel/src/lend.rs`), and `kernel_main`'s frame holds
a reference to each.

**The place.** A `LendOnce<T>` holds a value and a flag. Its one method,
`take`, sets the flag with an atomic swap and gives `&mut T` only if the
flag was clear: the first request gets the value, every later one
`None`, for as long as the kernel runs; nothing clears the flag or gives
the loan back. For a static the reference is `&'static mut`. The swap is
one indivisible read and write, so of all the requests exactly one finds
the flag clear, whatever runs: a fault or a non-maskable interrupt on
this processor, or another processor once there are more, gets nothing.
The file has one `unsafe impl Sync` (sharing the place never shares the
value, it hands it to one user, so the value must be `Send`) and one
`unsafe` block (the reference itself, made only after the swap found the
flag clear), and no hardware code, so `xtask` tests it: the first request
gets the value stored, a second and a hundredth get nothing, writes
through the loan reach the value, of sixteen threads asking at once one
gets it, and neither the place nor the three records' types is `Copy` or
`Clone` (a test that does not build if one is), so a record cannot be
copied out of its loan into a second one. The mirror's line and console
(`kernel/src/mirror.rs`, "The screen") have the same shape, a flag taken
by a swap and never waited for, but give the flag back after each use;
its static could become a `LendOnce` lent to the mirror alone, a later
change. The console's grid (`mirror::GRID`, "The screen") is a
`LendOnce` too, lent once to the console.

**The three records.** `space::device_area`, `frames::table_frames` and
`ecam::kept` each take their record from its private static; `kernel_main`
asks for all three just after the serial port is set up, before it reads
the hand-off, and passes the references on as it passed the locals
before. A fourth came later, the same way: `storage::driver`, the NVMe
driver's record of what it gave the controller ("Reaching a device",
"The state it is left in"), empty until the bring-up fills it, and
holding the I/O queue pair's frames too once the first read has taken
them. One more `LendOnce` is not taken by `kernel_main`: the 16 KiB copy
of the partition table's blocks in `storage.rs` ("The first read", "The
copy"), which only that step uses and takes itself, zeroed data that
holds no record. A second request is not expected anywhere: it prints `BISMUTH
KERNEL RECORD ERROR: <record> was lent before`, `<record>` being `the
device area`, `the record of table frames`, `the record of what the
walk keeps` or `the NVMe driver's record`, and the kernel stops with its failure code (exit code 67
under the boot test). No boot reaches that line; the second request's
`None` is tested on the development machine, for the place and for the
device area and the record of table frames through their own functions.
Not for `ecam::kept`: its record holds the walk's mappings
(`device::Registers`), and `ecam.rs` is not compiled on
the development machine, so no test there can ask it twice.

**What they cost.** A static whose bytes are all zero goes into the
kernel's zeroed data (`.bss`), which takes pages when the kernel is
loaded but no bytes of its file; any other goes into its initialised data
(`.data`), in the file too. The record of table frames (264 bytes, 272
with its flag) and the walk's record (3,168 bytes, 3,176 with its flag:
every slot empty, and an empty slot is all zero bytes) are zeroed data.
The device area is not: its first word, where the next mapping goes,
starts at the device area's base, `0xFFFF_8080_0000_0000`, so it needs
that constant, and its 536 bytes with the flag (the 520-byte record of
mapped ranges and that word) are the kernel's first initialised data.
Keeping the next address as an offset from the base would make it zero
too; it was left as it was. The lean kernel file grew by 1,086 bytes,
from 511,839 to 512,925: 536 of the device area, 320 of code (the
functions that lend the records and print the error line, less the
check moved out of the leak test's lender), 168 of read-only data (120
of them the error line's texts), 8 fewer of padding between segments, and 64 and 6
for the new section's header and name; its loaded pages from 141 to 142,
the writable segment's 3,448 more bytes of zeroed data and 536 of
initialised data taking it into one more page.

**What the stack gained.** In the debug kernel the boot test runs, every
`stack=` figure came down by 3,904 bytes when the records moved, with
256 MiB and with 5 GiB alike (a historical figure). The three records
are 3,960 bytes (528, 264 and 3,168); the 56 the frame did not lose are,
by the count of what it held then and not read from the compiled code,
the references (three locals and one inside `Memory`, which shrank by
256 bytes) and the debug build's slots for the three answers before they
are checked.

**Exactly one device area.** The soundness of `device::lend_bytes`, and
of every register access, rests on no physical page being mapped twice,
which the device area's record of what it mapped enforces only if every
device mapping is recorded in the same one. `DeviceArea`'s constructor
is now private outside the tests (`DeviceArea::new` exists only under
`cfg(test)`, for the tests' own areas, the screen's among them), so the
static's value is the one device area the kernel can have, and
`device_area` lends it once. A second could be had only by changing
`space.rs` itself. The other two records need no such guard: a second
record of table frames or a second walk's record would start empty, and
the tokens and the bus mappings they keep (`frames::Frame`,
`device::Registers`) are neither `Copy` nor `Clone` and made once each,
so no two records can hold the same one; their constructors stay
public.

**The fault path.** No fault-time code touches any of the three records:
the fault report (`vectors::report`) writes to the serial port, which
hands the text to the mirror; the timer's handler touches only atomics
and the end-of-interrupt register; the panic handler only the serial
port. None asks for a record, and should one ever do so it would find
the flag set (the three are taken before anything else can fault but
the processor's own tables) and get nothing, so it could not reach a
record that `kernel_main`'s code is in the middle of using. A fault while
a record is being taken interrupts either before the swap, when nothing
has been lent, or after it, when the loan is made.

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
| 257 | `0xFFFF_8080_0000_0000` to `0xFFFF_80FF_FFFF_FFFF` | The device area: devices' registers, uncached | The kernel, from its frame tracker | Grows upward, one mapping at a time; nothing is ever unmapped or handed out twice, and no device page is mapped twice |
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
`the record of the kernel's table frames is full, runs: <n>` (it cannot
be, for the first table: it is there for completeness),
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
here as far as the tables go, but a device the firmware left able to
reach memory may still be using it, and the rule in "Reaching a device"
("What the firmware leaves, and what the reset leaves") says when it may
be given out. The kernel does not reclaim it yet (and the tracker does
not cover all of it: issue 77).

**Where it sits in the order.** The proof of the map, the ACPI reading
and the tracker come first: the switch needs the map proved (it reads
the tables through it) and a frame from the tracker, and the tracker's
block and the copy of the regions are reached through the map with
`'static` lifetimes, which hold only while the map stays where it is. The
switch keeps entry 256, and with it every address of the map, exactly
where it was: one of the 35 addresses compared is the block's. The
device mapping comes next, under the new table, then the leak test, so
its counts include the table frames, then the interrupt controllers and
the timer, then the walk of the PCI buses, then the screen (below), then
the deliberate faults, so they run on the kernel's own table and their
reports reach the screen.

**The kernel's tables in memory.** The `paging` library asks for a table
as `&mut [u64; 512]`, by address. `physical::OwnTables` gives it frames
from the tracker and lends each table through the map, as words of
usable memory (`Physical::usable_words`, which refuses anything not
usable inside the reach), but only a frame the record of the kernel's
table frames holds (`frames::TableFrames`, a static lent once by
`frames::table_frames` and reached through `Memory`). A table
stays in use for as long as the kernel runs, so the record keeps each
table frame's token for good: `OwnTables` puts the token of every frame
it takes into the record before the library has the address, and
nothing ever takes one out, so no table frame is freed, and no other
lender has its token. The record is a fixed table of 16 runs of
neighbouring frames, no heap: the tracker hands out the lowest free
frame, so the kernel's table frames lie side by side, one run under
QEMU (the top-level table and the device area's tables, taken one after
another; the leak test gives back every frame it takes, so the tables
taken after it carry on the run). A frame that would
start a seventeenth run is given back to the tracker and the mapping
refused with `the record of the kernel's table frames is full, runs:
16`. A usable frame the record does not hold is refused like any other
table that may not be lent, whatever address the library asks for, so
the soundness of a lend no longer rests on which tables the library is
walking, and the trait's `&mut self` means only one is lent at a time.
It has two `unsafe`s: the contract of `OwnTables::new`, which is now
only `usable_words`'s (the kernel's copy of the regions and a proved
map), stated by its four callers, and the block in `OwnTables::table`
that calls `Physical::usable_words` to lend a table. The processor reads the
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
vol. 3A, chapter "Memory Cache Control", "Programming the PAT"), if any
of its pages was mapped before as a device's (two writable views of one
device), if the record of what is mapped has no room for it, or if it
does not fit what is left of the device area (`space::plan`). An
accepted range's addresses are handed out at once, upward, and never
again, and its physical pages recorded as mapped, even if the mapping
then fails part way. Its tables come from the
tracker, zeroed by the library; its pages are readable and writable,
never executable, and uncached; it returns the address of the first
byte asked for. Nothing is unmapped, in this task or the device area's
design: a device's mapping lasts as long as the kernel. No translation
needs flushing: every entry written was not present, and the processor
caches no translation from an entry that is not present (SDM vol. 3A
ch. 4, "Invalidation of TLBs and Paging-Structure Caches", "Optional
Invalidation").

The host regression calls actual `device::map` with `OwnTables`, a real
tracker and its frame tokens. Only two frames are available, at the
physical map's reach; the root lies past them. Every table loan is refused
before making a host pointer, returning scratch, so descent allocates two
frames and then runs out before mapping even the first page. The public
error must be `NotLent(root)`, ahead of the allocation failure. Both tokens
stay kept, and the tracker's in-use and recount totals agree. An unaligned
request reserves four whole pages: retries of each page, including the
unattempted tail, must report `Mapped` without changing counts or the
reservation, and the next disjoint plan starts after all four virtual
pages. This tests failure retention, not preservation of a successfully
mapped page prefix or real device access. `xtask` compiles `device.rs` for
this test using the kernel physical module instead of its boot module.

**What has been mapped.** The device area records the physical pages it
has mapped (`space::DeviceArea`, a `space::Ranges`), so the same device
is never mapped twice and a range that covers a device mapped before
(a frame buffer whose stated range runs over an interrupt controller,
say) is refused with `the range overlaps a device mapped before at
<address>`, the first such page; the refusal comes after the map's own,
so memory the map covers is still reported as such. The record is a
fixed table of 32 ranges with no heap: a range that touches one already
recorded, end to start, joins it, so the PCI walk's buses, 1 MiB each
and side by side when the buses walked are, take one entry however many
there are. QEMU's machine records five ranges (the local and I/O
interrupt controllers, the HPET, the buses walked, the frame buffer); a
walk that took every other bus of a segment would take one entry a bus
and fill it. When it is full, a range that would need a 33rd entry is
refused with `the record of device mappings is full, ranges: 32` before
anything is mapped; a range is never mapped and then forgotten. Whole
pages are recorded, so two devices whose registers share a page cannot
both be mapped; a driver needing both would share the one mapping.
`space::commit` first checks that the plan starts at the next address
still available. If another plan was committed meanwhile, it refuses
with `the device area has advanced since the mapping was planned`, even
when enough space remains. A plan at the current starting address that
is too long instead reports `the range does not fit what is left of the
device area, pages: <count>`. Each refusal leaves both the next address
and the record of physical ranges unchanged. `device::map` makes its
plan and commits it immediately, before building the mapping. All of
this holds only if every mapping is recorded in the same area, and there is one:
the kernel's, lent once by `space::device_area`, its constructor private
outside the tests ("Records that live for the whole run").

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
`write_u32` is the same with one aligned volatile 32-bit store, refused
by the same `space::register_at` before anything is written; its
contract is that the four bytes are a register that may be written whole
and that the value has no effect the caller has not accounted for.
`register_address` gives a register's checked address without touching
it, for the timer's handler, which writes the end-of-interrupt register
without the `Registers` at hand.

**The first mapping, and its line.** The kernel maps the local interrupt
controller, at the address the ACPI line gives (`0xfee00000` under
QEMU), one page, the 4 KiB its registers take, and reads its version
register at offset 0x30, which is read-only and changes nothing when
read (SDM vol. 3A, "Local APIC Version Register"). The same mapping is
what the kernel programs the controller through afterwards ("The
interrupt controllers"). The MADT always gives an address (its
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
block the map maps at <address>`, `the range overlaps a device mapped
before at <address>`, `the record of device mappings is full, ranges:
<n>`, `the range does not fit what is left
of the device area, pages: <n>`, `no free frame for a table`, `the
record of the kernel's table frames is full, runs: <n>`, `a table
may not be written at <address>`, `the table builder refused the mapping
at <address>`, `the page is not mapped as it should be at <address>`,
`the page attribute table does not make entry 3 uncached: <value>`, `the
register may not be read at <offset>`, `the register is not 4-byte
aligned at <address>`; and the kernel stops. The
refusals of ranges, those two among them, and of a full record of table
frames are tested on the development machine (`kernel/src/space.rs`,
`kernel/src/physical.rs`), not booted: QEMU's tables give no range that
would meet them.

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

## Who owns which vector

| Vectors | Owner | What happens if one arrives |
|---|---|---|
| 0 to 31 | The processor's exceptions (SDM vol. 3A, "Exception and Interrupt Vectors") | The fault report |
| 32 to 47 | The two legacy 8259 controllers, moved here and masked | The fault report (`interrupt`): none should come, both are masked and so is LINT0, where the primary's output arrives |
| 48 (30h) | The local timer | Counted, ended, returned from |
| 49 (31h) | The local error entry, masked | The fault report |
| 50 to 254 | Nobody | The fault report |
| 255 (FFh) | The spurious interrupt | Counted, returned from, never ended |

The table is `timing::owner` (`kernel/src/timing.rs`), tested on the
development machine; `vectors::stub` picks each gate's stub from it, so
only 48 and 255 lead to the returning path. 255 is the spurious vector
because the `bismuth-apic` library keeps it for that (`Vector::SPURIOUS`,
which no other entry may take) and its low four bits are all ones, what P6
and Pentium processors force them to (SDM vol. 3A, "Spurious Interrupt");
the kernel relies only on 255 reading back as 255, which it checks
(`spurious=0x1ff` on the `LAPIC` line), not on newer processors letting
those bits be written. Neither returning vector is one for which the
processor pushes an error code (8, 10 to 14, 17, 21, 29 and 30), so the
returning path's frame is never off by eight bytes. The timer's vector is
in priority class 3 (its high four bits), above the legacy range, with
the task priority set to 0 so every class is let through.

The `fault-last-vector` scenario used `int 255` to show the table's last
gate leads to the report. Since 255 now returns, it became
`fault-unowned-vector`, which raises `int 254`, the last vector nobody
owns; that gate 255 exists is shown on every boot instead, by the
kernel's own `int 255` before interrupts are turned on (`returned=1`): a
table one entry short would make it a general-protection fault and a
fault report.

## The interrupt controllers

`start_timer` in `kernel/src/main.rs` runs after the leak test and before
the deliberate faults: after the leak test so that line keeps its
counts (the new mappings take no table frame under QEMU anyway: they
land in the device area's first last-level table), and before the faults
so every fault scenario is taken with the controllers set up, and one,
`fault-interrupts-on`, with the timer running. The walk of the PCI buses
(below) and then the screen ("The screen") come between it and the
faults, so they too run with the controllers set up, and in the
`fault-interrupts-on` kernel with the timer running (its handler prints
nothing, so it never enters the screen's console). Interrupts stay off
(`RFLAGS.IF` clear, as the boot stage left it) until the ticks, so no
maskable interrupt can arrive before every controller is set. The reads
and writes are in `kernel/src/controllers.rs`; what to write, in what
order, what must read back and every refusal are in `kernel/src/timing.rs`,
tested through `xtask`. In order:

1. **The legacy controllers**, if the MADT's `PCAT_COMPAT` flag says they
   are there (QEMU: `pic=1`): the ten writes `bismuth_apic::legacy::setup`
   gives, which move their vectors to 32 and 40 and mask every line, then
   both masks read back from the data ports (8259A data sheet, "Operation
   Command Words"), which must be FFh. Line: `BISMUTH KERNEL PIC base=0x20
   masks=0xff,0xff`, or `BISMUTH KERNEL PIC none`.
2. **The local controller.** `CPUID` leaf 1 must report one (EDX bit 9;
   SDM vol. 2A, "CPUID"). Then `IA32_APIC_BASE` (MSR 1Bh, SDM vol. 3A,
   "Local APIC Status and Location"): bit 11 (enabled) set, bit 10 (x2APIC
   mode, where the memory interface is off: "x2APIC Mode") clear, and its
   base, bits 51:12, equal to the address the ACPI line gives (the MADT's
   field, or the address override's when there is one, which can be above
   4 GiB; the mapping does not care, since the controller is mapped as a
   device, never through the map). Then, in this order, through the
   mapping made for the `DEVICE` line: the task priority to 0; the
   spurious-interrupt register to vector 255 with the software enable
   (before any entry is unmasked: while the controller is software
   disabled its entries' mask bits stay set, SDM "Spurious Interrupt"); the
   timer's entry one-shot and masked on vector 48, its initial count 0,
   which stops it (QEMU's firmware leaves it periodic, on vector 32,
   masked and counting: the kernel assumes nothing and writes every
   field), and its divisor 16; the error entry masked on vector 49; LINT0
   and LINT1; and the error status register written with 0, then read
   ("Error Handling"). Every register is read back: a local vector table
   entry must be what was written but for its delivery-status and
   remote-IRR bits, the others exactly.

   **The other entries**, which the kernel does not use but real firmware
   may have armed, are masked next: as many as the version register's
   count of entries (bits 23:16, plus one) says exist, the performance
   counters' entry (340h) from five entries (the P6 family), the thermal
   sensor's (330h) from six (the Pentium 4) and the corrected machine
   check's (2F0h) from seven (from the Nehalem microarchitecture on; SDM
   vol. 3A, "Local APIC Register Address Map", "Local Vector Table" and
   "Local APIC Version Register", the offsets and the rule written from
   memory of the manual). Each is read, written back with its mask bit set
   and its vector and delivery mode as the firmware left them, and must
   read back so but for its status bit (`timing::other_entries`,
   `timing::masked_entry`). QEMU's controller has six entries, so two:
   `others=2`.

   **LINT0 and LINT1** follow the MADT's local APIC NMI entries (type 4,
   ACPI 6.5, section 5.2.12.7): one applies to this processor if its UID
   is FFh or the UID of the local APIC entry whose ID is this processor's
   (the ID register, bits 31:24). An input such an entry names gets the
   NMI entry `Lint::from_acpi_nmi` builds, unmasked; the first entry for an
   input wins. An input no entry names is masked: LINT0 as ExtINT, LINT1
   as NMI. QEMU's MADT has one entry, FFh, conforming flags, LINT1, so
   LINT1 reads `0x400` (NMI, edge, active high) and LINT0 `0x10700`. The
   newer form for x2APIC processors (type 10, section 5.2.12.13), which
   the ACPI reader returns as `LocalX2ApicNmi` and the `ACPI` line counts
   (`x2nmis`), is not acted on: it describes processors listed in x2APIC
   entries, and this one runs in xAPIC mode with an 8-bit ID ("The ACPI
   tables" says what x2APIC mode will need). An NMI that arrives goes to vector 2's stub, the
   fault report on its own stack, as before.

   **The return path's own test.** Then, interrupts still off, the kernel
   loads every general register but `rsp` with a known value in one
   `asm!` block (saving and restoring `rbx` and `rbp` itself, which cannot
   be operands), sets the direction flag (DF) and every arithmetic flag, raises `int 255`, and
   requires every register, the stack pointer and the flags back as they
   were, the spurious count one higher, and the handler's count of ends
   of interrupt unchanged: the spurious vector must send none
   (`vectors::check_return_path`). The path gives the registers it saved
   a pattern before restoring them, so a register it stopped saving comes
   back wrong whatever the handler happened to leave in it. DF is set only
   inside assembly. The returning path captures the live flags immediately
   after its production `cld`; if DF is still set, it poisons saved `rax`
   and clears DF before calling Rust, so the register comparison reports
   the failure without breaking Rust's entry contract. The probe captures
   the flags restored by `iretq` before clearing DF to return to Rust.
   The same test runs again across a real tick once the ticks are counted ("The ticks"
   below). Line: `BISMUTH KERNEL LAPIC id=0 msr=0xfee00900 spurious=0x1ff
   timer=0x10030 lint0=0x10700 lint1=0x400 error=0x10031 esr=0x0 others=2
   returned=1`.
3. **The I/O controllers.** Each the MADT lists (type 1, from the table's
   entries, not the summary, which keeps only the first) is mapped, its
   select register at 0 and window at 10h, 14h bytes (82093AA data sheet,
   "Register Description"); its version register (index 1) is read through
   them, which gives its inputs (bits 23:16, plus one, at most 120, the
   most an 8-bit index reaches); and every input is masked, the low half
   of its redirection entry first with the mask bit, then the high half,
   and the low half read back masked. Nothing is routed: the timer used is
   the local controller's own, and routing a line with the interrupt
   source overrides (on QEMU, ISA line 0 arrives at input 2) is for the
   first device that needs one. Line: `BISMUTH KERNEL IOAPIC id=0
   at=0xfec00000 gsi=0 version=0x20 inputs=24 masked=24`. The legacy
   controllers are masked in step 1, before this.

**The other processors.** Only the first runs any of this. In the
`processors` scenario the second is left as the firmware left it after
its MP services ended (waiting, not running kernel code); the kernel
sends it nothing, and nothing can interrupt it: no I/O controller input
is unmasked and the local timer is the first processor's own.

**When it goes wrong.** `BISMUTH KERNEL INTERRUPTS ERROR: ` and one of:
`the processor has no local interrupt controller`, `the local interrupt
controller is disabled: IA32_APIC_BASE=<value>`, `the local interrupt
controller is in x2APIC mode: IA32_APIC_BASE=<value>`, `the local
interrupt controller is at <address>, the ACPI tables say <address>`,
`an NMI entry names local input <n>`, `an NMI entry has reserved flags`,
`the local register at <offset> read back <value>`, `the legacy
controllers' masks read back <value>,<value>`, `int 255 did not return as
it must`, `a timer tick did not return as it must`, `before interrupts
are on: in-service=<vectors> requested=<vectors>` (each list at most six
vectors, then `,...`, or `none`), `the I/O interrupt controller at
<address> states more inputs than 120: <n>`, `the I/O interrupt
controller at <address> did not mask input <n>`; a mapping refused prints
the `DEVICE ERROR` line. The kernel stops with its failure code. On QEMU
none of these comes; they are tested on the development machine, and
the return path's two tests and the in-service check were shown in QEMU
with temporary changes (a register's save dropped, an end of interrupt
sent for the spurious vector, a self-interrupt left requested).

## Calibrating the timer

The local timer counts at a rate that differs between machines, and
QEMU's processor states neither a time-stamp counter rate nor a
constant-rate counter (verification of issue 69), so the kernel measures
it. The owner's choice (issue 59): against the HPET where the ACPI tables
list one, else against the legacy interval timer's channel 2. Both sit
behind one interface, `controllers::Reference`, read as raw counter
values that `timing::Tally` adds up, wrapping: the HPET's main counter
up, 64 or 32 bits; channel 2 down, 16 bits.

**The HPET.** From the HPET table (`bismuth_timers::hpet::Description`),
which the ACPI reading kept once the library's reader accepted it ("The
ACPI tables"), its base must be non-zero and on a 4 KiB boundary
(`timing::hpet_base`, `timing::check_hpet_base`; the library's reader
does not check these). A page-aligned base leaves the registers inside
its page, so they cannot wrap past the top of the address range; a base
past the processor's physical addresses is refused by the device
mapping. A base refused here, or HPET tables listed and every one refused
by the reading, means the kernel says so in `BISMUTH KERNEL CLOCK
FALLBACK to the interval timer: <reason>` and uses the interval timer
instead (for every table refused, the last one's reason as its skip line
words it, such as `the HPET table at 0xf777000 fails its checksum`). The
HPET is mapped as a device, 500h bytes: its general registers and as
many as 32 timers' at 100h + 20h × N, which pass the 400h of the
library's `REGISTERS_SIZE` from the 25th timer on, all inside its page.
Its capabilities register is read, and its period must be from 1 fs to
the specification's limit of 100 ns (`Capabilities::read`; IA-PC HPET
1.0a, section 2.3, "General Capabilities and ID Register"); QEMU's reads
`0x009896808086a201`: 10 ns, a 64-bit counter, three timers.

**Its timers' interrupts are turned off** before its counter can run, so
that none the firmware left enabled can fire: a timer set for message
delivery reaches the processor without passing an I/O controller input,
so masking those inputs does not stop it. For every timer the
capabilities register says exists (bits 12:8, plus one), the
configuration and capability register is read and written back with
Tn_INT_ENB_CNF (bit 2) clear and every other bit as read
(`timing::hpet_timer_off`), and must read back so. The value is the
library's `TimerConfiguration::apply` of what was read with only the
enable cleared; `apply` refuses a route the timer cannot take, and QEMU's
timers reset to one (`0x00ff010400000030`: route 0, which their routes
`0x00ff0104` leave out, unused while the interrupt is off), so for such
a value it is what was read with bit 2 cleared, which is what `apply`
gives whenever it accepts.

If its configuration says the counter is halted (ENABLE_CNF clear;
QEMU's firmware leaves it so: `started=1`), the kernel sets ENABLE_CNF,
keeping the other bits as read. It never writes the main counter, which
would need it halted first: only differences are used. A 64-bit counter
is read in halves, high, low, high, and if the two highs differ the low
half again (`timing::counter_from_halves`); a 32-bit one's readings are
taken far less than 2^32 ticks apart (42.9 s at 100 MHz).

**Checked against the interval timer.** A clock whose stated rate is
wrong makes the calibration wrong, and the ticks' time, measured by the
same clock, agrees with it: with the HPET's stated period doubled (a
temporary change), the kernel ticked at 200 Hz while saying 100, and its
check of the ticks passed. So where there are both, the kernel counts
one against the other before calibrating: it sets the interval timer's
channel 2 counting (as below) and, if it moves, counts it over 10 ms of
the HPET (`timing::CHECK_NS`), reading the HPET just before and just
after each of its readings. The two agree if the interval timer's time
lies within the HPET's bracket widened by `timing::CLOCK_TOLERANCE_PERCENT`,
1%, either way (`timing::check_clocks`). Before comparing, it refuses
reversed tick bounds, any tick-to-nanosecond conversion that does not fit,
and a combined bracket wider than `timing::WIDEST_BRACKET_NS`, 100 us.
The width is the checked difference of the tick bounds, converted to
nanoseconds with rounding up; exactly 100 us is accepted. A wider bracket
is inconclusive, rather than evidence that the clocks disagree.
A host that stalls the guest for longer than one turn of the interval
timer's 16-bit count (54.9 ms) between readings makes it lose that turn,
which one attempt cannot tell from a wrong clock. An error from `timing::check_clocks` starts another attempt, up to
`timing::CHECK_ATTEMPTS`, 3 attempts in total; if none succeeds, the last
error is returned. Errors while reading the counters or waiting end the
comparison immediately. Three wide attempts on a busy host can therefore stop the boot.
The bound limits measurement uncertainty; it does not guarantee that
accepted clocks differ by strictly no more than 1%. The bracket still
widens the tolerance, but a multi-millisecond stall can no longer conceal
a grossly wrong clock in a successful comparison.
They are emulated from the same clock in QEMU: on an idle host the
interval timer's time was within 0.1% of the middle of the HPET's
bracket, and on a loaded one, where stalls widen the bracket, they
agreed on the first attempt on every boot seen ("Measured" below). With
the doubled period the kernel now stops with `the HPET and the interval
timer disagree: hpet=10008800ns pit=5003429ns over the same stretch`.
Where the interval timer does not move, or with only the interval timer,
there is nothing to check against, and the line says `checked=0`. Line:
`BISMUTH KERNEL CLOCK hpet at=0xfed00000 period=10000000 bits=64
started=1 timers=3 checked=1 hpet=10024700ns pit=10014400ns`: the
attempt they agreed on, the middle of the HPET's bracket and the
interval timer's time.

**The interval timer**, when no HPET table is listed: channel 2 is set
counting down from 65536 over and over in rate-generator mode (mode 2),
in the order gate off, command, count (0, meaning 65536, low byte then
high), gate on, with port 61h written as `pit::gate_off` and
`pit::gate_on` give (speaker off); it is read with the counter latch
command and two reads of port 42h (82C54 data sheet, "Counter Latch
Command"). Its rate is the PC's 105/88 MHz (`pit::RATE`). Readings must
be less than 65536 ticks, 54.9 ms, apart: the waits read it every turn,
microseconds apart. A free-running count serves both the calibration and
the 100 ms the ticks take, longer than one 16-bit count lasts; so the
rule that a one-shot count of N times between N and N + 1 periods does
not apply here, though each reading is still off by up to one tick.
Line: `BISMUTH KERNEL CLOCK pit channel=2 checked=0`. QEMU leaves its HPET out with
`-machine hpet=off` (QEMU 11.1 lists the option under `-machine q35,help`),
which the `no-hpet` scenario uses; `hpet=off,pit=off` leaves the interval
timer out too, for the `no-clock` scenario.

Either clock must be seen to move within `timing::ADVANCE_READS`
(100,000) reads, or the kernel says `the reference clock did not move in
100000 reads`. After that, every reading goes through `timing::Tally`,
which refuses a clock that goes backwards (`the reference clock went
backwards: from <reading> to <reading>`): a 64-bit counter read lower
than before, or a 32-bit one that moved by half its range or more
between two readings microseconds apart. The interval timer's 16-bit
count cannot show its direction, since any reading is a step down from
the last modulo 65536; against the HPET a wrong one would disagree. It
also refuses a clock that reads the same `timing::STALL_READS` (100,000)
times in a row during a wait (`the reference clock stopped: it read the
same 100000 times in a row`). Both were shown in QEMU with temporary
changes: an HPET read as 2^64 - 1 less its count, which before this
check ended in `no tick within 50000 us`, and a clock that stops once
the calibration starts.

**The measurement.** The timer's entry is one-shot and masked, divided by
16 (step 2 above); it counts down while masked (QEMU confirms: the
calibration reads a count). The kernel reads the reference, writes the
initial count 2^32 - 1, which starts the count, and reads the reference
again; waits until 10 ms of reference time have passed
(`timing::CALIBRATION_NS`, rounded up to whole ticks: 1,000,000 HPET ticks,
11,932 interval-timer ticks); reads the reference, the current count and
the reference again; and stops the timer. The reference time is taken
between the middles of the two pairs of readings
(`timing::between_middles`), so a delay next to either access counts
half. The rate is the counted ticks times the reference's rate over the
reference ticks, exactly, with the library's `frequency`, rounded to the
nearest Hz (`timing::calibrated_rate`); a count of zero, a count that ran
out, or a rate that rounds to zero is refused. The periodic initial count
for 100 Hz is the rate over 100, rounded to the nearest, from 1 to
2^32 - 1 (`timing::periodic_count`).

**More than one measurement.** One measurement alone is wrong whenever
the host stalls the guest inside one of its brackets: the middle of that
bracket is then far from the moment the count started or was read, and
the rate is off by up to half the bracket over the 10 ms. A stall
anywhere else does not matter, since QEMU's HPET, interval timer and local
timer all follow the host's clock (with QEMU suspended from the host a
millisecond at a time during the calibration, every measurement whose
brackets stayed narrow came within 0.13% of nominal). Under QEMU the first
measurement's brackets are always wide, 0.19 to 0.59 ms on a loaded host
without forced stalls (0.18 to 0.49 ms on an idle one, against 14 to
34 µs for the later ones), and it reads up to 2.3% high: likely QEMU
translating the code it runs for the first time, inside the start
bracket. That was the old single measurement, and why the rate used to
read up to 3% high on a loaded host, and 5.7% once. So the kernel measures up to
`timing::MEASUREMENTS`, 5, times, until two agree (`timing::settle`):
a measurement whose two brackets together are wider than
`timing::WIDEST_BRACKET_NS`, 100 µs (so at most 0.5% of error), is set
aside; of the rest, the first two to agree within
`timing::AGREE_PER_10000`, 0.5% of the lower, give their mean. If no two
agree by the fifth, the rate is the median of those not set aside (of all
of them if every one was), the line says `agreed=0`, and the kernel goes
on. Each measurement is one 10 ms wait of the reference with its own
bound, so the calibration takes 20 ms at the least and 50 ms at the most
where it used to take 10; under QEMU it took three (30 ms) on most boots,
the first being set aside.

**The ticks.** First the local controller's in-service and request
registers are read (eight words each, at 100h and 200h; SDM vol. 3A,
"Interrupt, Task, and Processor Priority", from memory): a vector the
firmware left in service would hold back every interrupt of its class
and below until an end of interrupt nobody sends, and one left requested
would be delivered at once, to a gate that reports it as a fault, so any
bit set stops the kernel with a line naming the vectors
(`timing::check_idle`; shown in QEMU with a self-interrupt on vector 64
left requested, which before this check gave `BISMUTH KERNEL FAULT
vector=64 interrupt` at the first `sti`). Then the timer's entry is made
periodic and unmasked on vector 48, the end-of-interrupt register's
address given to the handler, the initial count written (which starts
it), and interrupts turned on. The kernel waits for the first tick for at
most `timing::FIRST_TICK_WAIT_NS`, 2 s, of reference time, then for 10
more for at most `timing::TICKS_WAIT_NS`, 5 s, reading the reference every
turn (`timing::count_ticks`). Each count it keeps is the one the wait's
condition saw, never read again after it, so a tick that lands just after
can neither add an eleventh nor move the start by a period. Then, with
the ticks counted, it waits with `hlt` for one more tick with every
general register holding a known value, as the `int 255` test does, and
requires them, the stack pointer, DF and the arithmetic flags back
(`vectors::check_tick_return`). Then it turns interrupts off, masks the
timer and stops it, whatever happened, before it reports anything.

The elapsed time is the reference time from the turn that saw the first
tick to the turn that saw the tenth after it. It must be at least
`timing::LEAST_PERCENT`, 70%, of 10 periods, 70 ms. Ticks are never
early by the timer's own count, so taking clearly less than their time
means the calibration or the count is wrong: a timer running twice as
fast as asked takes at most half. The first tick seen being late
shortens the time from it to the tenth after it, the later ones keeping
to the timer's schedule, so 30%, three periods, is left for that. There
is no most: under QEMU without acceleration the ticks arrive when the
host gets round to them, so how late they are measures the host, not the
kernel (with one other QEMU running, ten ticks took 155 ms, about
15.5 ms each, on nearly every boot; "Measured" below). Line:

`BISMUTH KERNEL TIMER clock=hpet lapic=62501655 measured=3 wide=1 agreed=1 divide=16 asked=100 count=625017 ticks=10 elapsed=100279us stack=...`

the clock, the measured rate after the divisor, how many measurements
were taken, how many of them were set aside for a wide bracket and
whether two agreed, the divisor, the rate asked, the periodic count, the
ticks counted after the first, their time in microseconds, and how deep
the stack went from before the calibration to after the last tick,
interrupt frames included, measured as the proof's figure is (from the
stack's top, so it includes `kernel_main`'s and `start_timer`'s frames).
The register tests' arrays and `hlt` interrupt frame sit on it, and so do
the calibration's several measurements (`calibrate_and_tick` keeps them
for `timing::settle`). It is deepest in the `screen-scroll` kernel, whose
`kernel_main` frame is a little larger, as its `PHYSICAL MAP` and `PCI
WALK` figures show too, and a little deeper with `fault-interrupts-on`
than in the normal kernel; each scenario's figure, the deepest and its
room under the boot test's bound of 16 KiB are in `snapshots/stack.txt`.
That room was once down to 912 bytes, when `kernel_main` held the three
long-lived records in its frame, before they moved into statics
("Records that live for the whole run"; a historical figure). Taking the
reference clock out of its reference by value, when `kernel_main` came
to keep it for the NVMe controller's reset, at first cost 272 bytes in
all, the debug build copying the whole reference onto `start_timer`'s
frame (a historical figure).

**Every wait is bounded.** Each is a counted loop that reads the
reference clock every turn, at most `timing::turn_limit` turns: the
wait's reference time over `timing::LEAST_TURN_NS`, 50 ns, less than any
clock read takes, so a clock that keeps time never meets it. The waits on
the timer also end at their reference time. The bounds as they stand:

| Wait | Ends at, by the reference clock | Turns at most | A clock that stops | A clock that creeps |
|---|---|---|---|---|
| The clock moving at all | - | 100,000 reads | `did not move in 100000 reads` | - |
| The HPET against the interval timer, each attempt | 10 ms of the HPET | 200,000 | `stopped: ... 100000 times in a row` | `a wait reached its bound of 200000 turns` |
| Each of the calibration's measurements, at most 5 | 10 ms | 200,000 | the same | the same, in under a second |
| The first tick | 2 s: `no tick within 2000000 us` | 40,000,000 | the same | `... 40000000 turns`, minutes |
| The ten ticks | 5 s: `only <n> ticks arrived in the time allowed` | 100,000,000 | the same | `... 100000000 turns`, minutes |
| The NVMe controller becoming ready, when found enabled and not ready | CAP.TO × 500 ms: `enabled but not ready within <n> ms` | CAP.TO × 10,000,000: 150,000,000 for QEMU's 15, 2,550,000,000 for the largest, 255 | `the clock failed: the reference clock stopped: ...` | `the clock failed: a wait reached its bound of <n> turns`, about 11.5 minutes, or 3.3 hours, at the 4.6 µs a turn measured |
| The NVMe controller's ready clearing, after CC is written or in a reset found under way | CAP.TO × 500 ms: `still ready <n> ms after CC was written`, `a reset found under way not done within <n> ms` | the same | the same, after `CC written; the clock failed: ` if CC was written | the same |

The two NVMe waits (`nvme::reset`, "Resetting it" in "Reaching a
device") take their time from the controller: CAP.TO × 500 ms, 7.5 s
for QEMU's TO of 15 and 127.5 s at most, TO being 8 bits. Their counted
bound is worked out as every other: the time over 50 ns, so CAP.TO ×
500,000,000 ns over 50 is CAP.TO × 10,000,000 turns. For a clock that
creeps that is long. At the 3.6 µs a turn measured below for a turn that
reads the HPET alone, 150,000,000 turns come to 540 s, about 9 minutes,
and 2,550,000,000 to 9,180 s, about 2.55 hours; but a turn of these waits
also reads CSTS, and the verifier measured one at about 4.6 µs under
QEMU on a loaded host (CSTS held at RDY 1 for 10,000 reads by a
temporary change, `waited=46438us`), which makes them about 690 s,
11.5 minutes, and 11,730 s, about 3.3 hours. A
controller found enabled and not ready meets both waits, one after the
other, so twice that. The kernel carries on after either, with its line,
but a boot held for hours is in effect a boot that hangs. A tighter
counted bound would be right for these two waits, since each turn reads
a device register as well as the clock; but how long such a read takes
at the least has not been measured on any real machine, and a bound
that a clock keeping time can meet turns a good reset into an error, so
it is left at 50 ns a turn until it has been.

A clock that stops is one that reads the same 100,000 times in a row
(`timing::STALL_READS`): with the HPET frozen once the calibration
starts (a temporary change that still reads it, so each turn costs what
it would), the kernel stopped with its line, and the boot took about as
long as a normal one, 3.6 to 3.9 s end to end: 100,000 turns at the cost
measured below come to about 0.36 s with the HPET and 0.1 s with the
interval timer. A clock that creeps moves too seldom to count as
stopped yet too slowly for the wait's time to come: one that moved a
tick every 50,000 reads from the calibration on ended at the calibration's
200,000 turns, the boot taking about 0.6 s longer than a normal one
with the HPET (4.1 to 4.3 s against 3.5 to 3.6 s) and 0.3 to 0.5 s with
the interval timer. Before this round every wait had one bound of 4,000,000 turns,
which with the HPET frozen took 13.9 s on a loaded host (about 3.5 µs a
turn), and with the interval timer 4.4 s; a single bound of 100,000,000
turns, tried on the way, took 419 s and 147 s with the creeping clock,
which is why each wait now has its own. Under QEMU without acceleration
on an idle host a turn costs about 3.6 µs with the HPET (2,726 to 2,809
turns in the 10 ms calibration) and 1.0 to 1.2 µs with the interval
timer (8,278 to 10,226). A timer that never fires ends after 2 s of
reference time (`no tick within 2000000 us`), which the `timer-masked`
scenario shows: its kernel leaves the timer's entry masked.

**Measured.** On the development machine (QEMU 11.1 without
acceleration, debug kernel, a 12-core host). With one measurement, as
before this change: over twelve runs of the boot test, 204 boots, seven
of the runs with three more QEMU boots of the normal disk and a release
build of the workspace running alongside the whole time ("loaded" below),
the rate ran from 62,105,555 to 66,035,689 Hz, 0.6% below to 5.7% above
QEMU's nominal 1 GHz over 16 (62,500,000); the highest failed the boot
test's 5% once. In 150 more loaded boots it ran from 0.04% to 2.98%
above; with QEMU suspended from the host for 1 ms in every 1.2 ms from
the `PIC` line to the `TIMER` line (forcing stalls into the calibration),
from 20.6% below to 43.5% above over 60 boots with the HPET, 31 of them
past 5%, and from 10.2% below to 19.5% above over 30 with the interval
timer. With the measurements of this change, on the same disk and load:
over 210 loaded boots and 917 more, from 0.16% below to 0.19% above
(62,401,406 to 62,620,544 Hz, the widest seen across both sets, not a
bound); with forced stalls, from 0.07% below to 0.07% above over
100 boots with the HPET and from 0.06% below to 0.08% above over 50 with
the interval timer. Every boot set the first measurement aside; loaded,
205 of the 210 took three measurements and 5 took four; with forced
stalls most took three and some four or five, and three of the 150
reported `agreed=0` (five measurements, four set aside, the one left
within 0.06% of nominal). Two measurements with narrow brackets in one
boot were never more than 0.27% apart. The ten ticks took from 91,502 to
184,034 µs over the same 1,127 loaded boots (the widest seen, not a
bound), and up to 162 ms and 170,007 µs on loaded hosts before
this round, when the kernel still refused them; with even one other QEMU
running, most boots took about 155 ms, the ticks coming about 15.5 ms
apart. QEMU's timers follow the host's clock and fire when the host gets
round to them, so under emulation the ticks' time depends on the host,
not the kernel, and the kernel holds it only from below. The HPET's
middle over the comparison ran from 10,015,500 to 16,101,100 ns (the
stretch lasting longer when the host stalls the guest), and the interval
timer's time was from 6.6% below to 2.2% above it on a loaded host,
within 0.1% on an idle one; every comparison agreed on its first
attempt.

**When it goes wrong.** `BISMUTH KERNEL TIMER ERROR: ` and one of: `the
HPET's period is zero or above 100 ns: capabilities=<value>`, `the
HPET's timer <n> kept its interrupt on`, `the reference clock did not
move in <n> reads`, `the reference clock stopped: it read the same <n>
times in a row`, `the reference clock went backwards: from <reading> to
<reading>`, `the HPET and the interval timer disagree: hpet=<ns>ns
pit=<ns>ns over the same stretch`, `a wait reached its bound of <n>
turns`, `the local timer ran out during the calibration`, `the
calibration counted no local timer ticks`, `no periodic count for the
measured rate: <n> Hz`, `no tick within <n> us`, `only <n> ticks arrived
in the time allowed`, `the ticks took <n> us, less than the least <n>
us`, `no time for <n> ticks fits in 64 bits`. The kernel stops with its
failure code. An HPET table refused while the tables were read (its
reason as on its skip line), or one with a base the clock refuses (`the
HPET's base is zero or unaligned: <address>`), is not an error but the
`CLOCK FALLBACK` line.

## The interrupt path

This is the kernel's first interrupt that returns. The two returning
stubs (`kernel/src/vectors.rs`) push their vector and jump to one path,
`bismuth_returning`, which:

1. pushes the nine registers a System V function may change (`rax`,
   `rcx`, `rdx`, `rsi`, `rdi`, `r8` to `r11`) and `rbp`; the function
   keeps `rbx`, `rbp`, `rsp` and `r12` to `r15` by the calling convention
   (System V AMD64 psABI, section 3.2.1). There are no vector or x87
   registers to save: the kernel's target, `x86_64-unknown-none`, is
   soft-float;
2. passes the vector in `rdi`, keeps the stack pointer in `rbp`, aligns
   the stack down to 16 bytes so the call leaves it 8 below a 16-byte
   boundary at the function's entry, as the convention requires, and
   clears the direction flag, which the convention requires clear. It
   captures the flags immediately after `cld` and tests DF (bit 10). If
   still set, it writes all ones to saved `rax`, 72 bytes above `rbp`
   (nine saved words above saved `rbp`), so the probe fails, and clears
   DF before the Rust call. This fallback makes removal of the original
   `cld` observable without ever calling Rust with DF set;
3. calls `vectors::interrupt`, which counts the tick in an atomic static
   and writes 0 to the end-of-interrupt register (SDM vol. 3A,
   "End-of-Interrupt (EOI)"), or for the spurious vector counts it and
   writes nothing, since the controller sets no in-service bit for a
   spurious interrupt ("Spurious Interrupt"); each end of interrupt is
   counted, so the self-test can see the spurious vector sends none;
4. gives the nine registers it saved for the call a pattern, all ones, a
   safeguard so that the self-test notices a register the path stops
   saving whatever the call left in it (with the save of `r8`, `r11` or
   `rbp` dropped, the earlier test, which only compared the registers the
   handler happened to change, passed; now each stops the kernel with
   `int 255 did not return as it must`, and with the `int 255` test
   passed by force, `a timer tick did not return as it must`);
5. puts the stack pointer back from `rbp`, pops the ten registers, drops
   the vector and returns with `iretq`, which restores `RIP`, `CS`,
   `RFLAGS` (interrupt and direction flags included), `RSP` and `SS` from
   the processor's frame (SDM vol. 3A, "Returning from an Interrupt or
   Exception Handler" and "64-Bit Mode Stack Frame"; vol. 2A,
   "IRET/IRETD/IRETQ").

**What it relies on.** Both gates are interrupt gates, so interrupts are
off while the handler runs and no maskable interrupt nests; the gates
name no interrupt stack, so it runs on the stack in use, the kernel's,
since nothing runs in ring 3; the code interrupted keeps nothing below
its stack pointer (the target has no red zone, `disable-redzone`); the
handler does not unwind (the kernel aborts on a panic) and touches only
atomics and the end-of-interrupt register, whose address is stored once,
before interrupts are turned on, from the controller's checked mapping,
which is never unmapped. The state it touches is atomic statics; the
frame tracker stays in `kernel_main`, and the device area in a static
lent once to it ("Records that live for the whole run").

**How deep it goes.** The processor's frame, 40 bytes (the processor
aligns the stack pointer down to 16 bytes first, which can add 8); the
vector and ten registers, 88; the return address, 8; and `interrupt`'s
own frame, a few words in the debug kernel: about 200 bytes on top of
what was running. The path's alignment adds nothing: the processor's
five words leave the stack pointer 8 past a multiple of 16 and the
eleven pushes bring it back to one, so its `and` never changes it; it is
kept as a cheap safeguard, should the pushes change. The `stack=` figure
on the `TIMER` line includes it, and the boot test holds it to 16 KiB
(the figures: `snapshots/stack.txt`).

**A fault inside the handler, or with interrupts on.** A fault is
delivered through its own vector's stub, which reports and stops, on the
same stack; with interrupts on the report is the same as with them off,
since the fault stubs do not depend on `RFLAGS.IF` and their gates turn
interrupts off on the way in. The `fault-interrupts-on` scenario shows
it: its kernel leaves the timer running and interrupts on after the
`TIMER` line, so its walk of the PCI buses and the start of its screen
run with ticks arriving,
then waits for one more tick (a counted loop; without one it
makes no fault and the kernel's normal end fails the test) and runs
`ud2`, and must report `vector=6 #UD` with `RIP` in its code. A fault
inside `interrupt` itself would be reported with its `RIP` there; no
scenario makes one. A non-maskable interrupt still goes to its own
stack's fault report, so returning from one with `iretq` (which would let
another in over its frame) does not arise.

## The PCI buses

Once its timer has ticked, the kernel finds the devices on the
PCI buses and prints one line for each function it finds. The walk only
reads: it sizes no address register, enables nothing and writes no
register, the command register included; it keeps what it found and the
buses' mappings for the drivers, the first of which sizes and writes
("Reaching a device"). What is walked, what is checked and what the lines
say is decided in `kernel/src/pci.rs`, which has no hardware code and is
tested through `xtask`; `kernel/src/ecam.rs` gives it the mappings and
the reads, and `kernel_main` calls it once, after the leak test and the
interrupt controllers and timer (`start_timer`), and before the screen
and the deliberate faults. Every byte of the MCFG and of the headers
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

**Finding the MCFG.** `acpi::read_tables` keeps the first MCFG listed
that it can read, whole, exactly its stated length, and that the
library's reader accepts, while it reads the other tables ("The ACPI
tables"); an unreadable or refused one is skipped there
with its line. QEMU's is the fourth table the XSDT lists, after the FACP,
the MADT and the HPET, at `0xf776000` in the capture
`acpi/tests/data/qemu-q35.md` describes, on which that is tested. No
MCFG is not an error: the kernel prints `BISMUTH KERNEL PCI NO MCFG`,
then the walk's line with nothing walked, and carries on. The library
checks the table (its checksum, its signature, a whole number of
entries) while the ACPI tables are read, and the walk is handed only a
table it accepted; one it refuses is skipped there with its line and the
next MCFG listed is tried. If every one listed is refused, that is not
an error either, since the kernel can do without the buses: it prints
`BISMUTH KERNEL PCI NO MCFG: ` and the last one's reason, such as `the
MCFG at 0xf776000 fails its checksum`, then the walk's line with nothing
walked (the `mcfg-refused` scenario). Otherwise it prints a line for each
entry before walking any:

`BISMUTH KERNEL PCI ECAM segment=0000 base=0xe0000000 buses=00-ff`

**What is mapped.** Configuration space is device memory, so it is
mapped with `device::map`, uncached. A whole window can be 256 MiB,
256 MiB of the device area for good and its table frames: mapped
straight after the pages mapped before it (on QEMU's machine the local
interrupt controller's, the I/O interrupt controller's and the HPET's,
one each), 128 last-level tables (one per 2 MiB; the first 2 MiB's table
is the local controller's) and no directory, as the test of `pci::table_frames` counts; at most 129
last-level tables and two directories wherever it starts. QEMU's machine
has one bus in use. So the kernel maps one bus at a time, 1 MiB, 256
pages, and only the buses it walks. Each entry's whole window is
checked for four-byte alignment, since the walk reads dwords, then
held to `space::plan`'s rules without mapping anything (not in or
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
the `paging` library's own count). The three pages mapped before the
walk on QEMU's machine (two without an HPET) leave the device area's
first last-level table with 509 pages free; bus 0's 256 pages fit in it,
so the walk of QEMU's machine takes no frame, and every second bus after
needs one more: in the `pci-bridge` scenario bus 1's pages run from the
first table into a second, which bus 2's share, one frame in all. The
kernel checks that each bus's mapping took exactly the frames planned,
and the walk's line gives them and the frames in use after it, which the
boot test holds to the leak test's: the block, the four table frames
before (the interrupt controllers' and the HPET's pages take none, being
in the local controller's table), and these.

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
only. For each bus scanned, another 256-bit set reserves the inclusive
secondary-to-subordinate ranges of accepted bridges on that bus. A later
sibling whose range overlaps is skipped; adjacent disjoint siblings and
children contained by their parent remain eligible. Only accepted bridges
reserve buses. This first-accepted traversal policy neither disables
bridges nor makes overlapping hardware routing safe.

**One odd function does not stop the walk.** A function the walk will
not follow is printed with what could be read of it, its line as below
and then ` skipped: ` and why; nothing behind it is walked, the walk
carries on, and it is counted on the walk's line (`skipped=`). Six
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
- `the bridge's buses overlap an earlier sibling's`: its inclusive range
  shares a bus with an accepted bridge on the same parent bus; a duplicate
  secondary bus keeps the preceding diagnostic;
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

`BISMUTH KERNEL PCI WALK entries=1 buses=1 functions=5 skipped=0 hosts=0 frames=0 in-use=9 stack=...`

the entries walked, the buses mapped and read, the functions found and
followed, the functions skipped, the other host bridges named, the
table frames the buses took, the frames the tracker has in use after the
walk, and how deep below the stack's top the walk took the stack,
measured as for the proof of the map. The walk does not search for the
MCFG: the ACPI reading keeps it, and the walk is handed it. On QEMU's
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
each may lead to (256 bytes), and the 32-byte reservation set for siblings
on the current bus; each function is printed as it is read,
and what is kept of it, with each bus's mapping, goes into the record
lent to `kernel_main` ("Reaching a device"), not onto the walk's stack. The deepest part was the mapping of
a bus: `Ecam::map_bus` held both the table builder's reader
(`physical::OwnTables`) and the lookup's (`physical::Tables`), each with
a 4 KiB buffer, about 9 KiB of frame, and called the builder's
constructor, about 4 KiB more, from inside it. The two steps are now
functions of their own, never inlined, so only one reader is on the
stack at a time; the split took the walk's figure down by 3,632 bytes
when it was made (a historical figure). The figure includes the frame of
`kernel_main` and the mapping's own depth; without the MCFG
(`mcfg-refused`) there is no mapping, and it is far smaller. The figures
are in `snapshots/stack.txt`. The boot test allows up to 32,768, so a
walk that grows much deeper fails there with half the stack free.

**When it goes wrong.** What is about one function is skipped, as
above. What is not stops the kernel: each is its own line, `BISMUTH
KERNEL PCI ERROR: ` and then: `the MCFG's entry <n> ends before it starts: buses <bb>-<bb>`, `... has a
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
the bridge's bus numbers; Intel Core i7 LGA2011 Datasheet Volume 2,
sections 3.2.4.13-14, for the inclusive secondary/subordinate forwarding
boundaries. Skipping overlapping siblings is the kernel's policy. That a
bridge's secondary bus lies above its own is how firmware numbers buses,
depth first, not a rule found in
those documents; the kernel makes it its rule. That a read of an absent
function on PCI Express may also set error status bits for the
unsupported request is from the PCI Express Base Specification's
completion rules, not checked section by section.

## Reaching a device

Once the walk is done, the kernel takes the first two steps of its
first driver: it finds the NVMe controller, reaches its registers and
reads what it says about itself; then it takes the controller from the
firmware, which under QEMU leaves it enabled and bus mastering ("What
the firmware leaves, and what the reset leaves", below): it resets it,
waiting against the reference clock for as long as the controller says
it may take, and turns its bus mastering off. The controller is then
disabled, has no queues, and may reach no memory. Then the third step brings it up under the kernel's
ownership ("Bringing it up", below): admin queues of the kernel's own in
three frames lent to it, bus mastering back on with pin interrupts off,
the controller enabled, and one Identify Controller command sent and
its completion polled for, so that it says who it is; it is left
enabled with those queues. Then the fourth step reads the disk ("The
first read", below): its first namespace identified, one I/O queue pair
made in three frames more, and the blocks of its partition table read,
checked with the `bismuth-gpt` reader and printed; it is left enabled
with both pairs. Nothing is written to a disk. A sizing that fails because the
address register does not read as found afterwards leaves both memory
and I/O decoding off, and the register may still hold what the sizing
wrote; the reset is then not reached. What the walk keeps, the writes to
configuration space, the sizing of an address register and bus
mastering are decided in `kernel/src/found.rs`; which controller, what
is read, the reset and the lines in `kernel/src/nvme.rs`, the first read
in `kernel/src/disk.rs`; all three have no hardware code and are tested
through `xtask`. `kernel/src/ecam.rs` gives
them configuration space and `kernel/src/storage.rs` takes the steps,
called once from `kernel_main` after the walk and before the screen.
A refused configuration read or write names the operation. If the
register lies outside the allowed range, the message gives its offset.

**What the walk keeps.** The walk used to print each function and drop
each bus's mapping once it moved on. It now keeps, in a record that
lives for as long as the kernel runs (`found::Kept`, in a static lent once
to `kernel_main` by `ecam::kept`: "Records that live for the whole run"), every
function it found and followed, with where it is, its vendor and device
IDs and its class, and the mapping (`device::Registers`) of every bus it
walked, so a driver reaches a function's configuration space again
through its bus's mapping, without mapping the bus a second time: the
device area never gives addresses back, and each bus is 1 MiB of it. The
record needs no heap: it holds the first 64 functions and the first 32
buses' mappings, about 3.1 KiB (3,168 bytes), zeroed static data, no
longer in `kernel_main`'s frame. Past either
bound the walk goes on as before, printing every function, and what is
past it is not kept: a function past the 64th is not in the record, and a
bus mapped past the 32nd is read while the walk is on it and then no
longer reachable (its mapping is not undone; nothing is). A function on
such a bus is kept, but has no way back to its configuration space, and a
driver for it gets an error line saying so. Either way the walk then
prints, after its own line,

`BISMUTH KERNEL PCI NOT KEPT functions=<n> buses=<n>: the walk keeps the first 64 functions and the first 32 buses' mappings`

which no machine the boot test runs reaches (QEMU's have at most nine
functions and three buses); its counts are tested on the development
machine. A function the walk skipped is not kept: a bridge it did not
follow, or a function whose address registers the reader refused, which
no driver could use.

**Writing configuration space.** A function's register is reached
through its bus's mapping at the function's own 4 KiB, `(device × 8 +
function) × 4096` bytes in (PCI Express Base Specification, "PCI Express
Enhanced Configuration Access Mechanism (ECAM)"), and refused unless its
four bytes lie inside those 4 KiB (`found::offset_in_bus`); then the
mapping's own check refuses it unless it lies inside the bus and its
address is a multiple of 4 (`space::register_at`, "Device memory"). A
write is checked exactly as a read, by the same two checks, before
anything is written, and is one aligned volatile 32-bit store
(`Registers::write_u32`). A write can move what a device decodes, turn its
decoding off or let it start accesses of its own, so the only way to a
function's configuration space for reading and writing is `ecam::config`,
an `unsafe fn` whose contract is that nothing else drives the function
and that every value written has no effect the caller has not accounted
for. The command register is the low half of the dword at 0x04 and the
status register the high half ("Configuration Space Organization"); the
status bits are cleared by writing ones ("Device Status"), so the
kernel writes the command register as a dword whose high half is zero,
which changes none of them.

**Sizing an address register.** The PCI Local Bus Specification 3.0
("Base Addresses", and its implementation note on sizing) gives the
procedure, and `found::size_bar` follows it over any configuration space
(`found::Config`), which the tests give as a fake function:

1. Read the command register and the register; a 64-bit register (bits
   2:1 of a memory register `10`) in the last of the six slots is refused
   before anything is written, and a slot past the six is refused.
2. Turn memory and I/O decoding off in the command register (bits 1 and
   0, "Device Control"), every other bit as it was, and read it back: a
   function whose decoding stays on is refused, the command register
   written back, the address register untouched; so is one whose command
   register may not be read back. With decoding off, the register's
   passing values decode nothing, so no access of anyone's can land on
   the device while it holds all ones.
3. Write all ones to the register, and to its high half for a 64-bit
   one, and read both back.
4. Write back what each held, the low half first.
5. Read each half back again. A half that does not read what was written
   back, or may not be read, may still hold all ones, so decoding is not
   turned back on: the command register is written with memory and I/O
   decoding off and every other bit as found, and the register refused
   with what it reads and the words that decoding was left off.
6. Only then write the command register back as it was, and read it
   back: one that does not take its value back is refused with what it
   reads.
7. Work out the size from the values read back with all ones, with the
   `bismuth-pci` library's `bar_size`: the bits that stayed zero are the
   size; none set is a register that is not implemented; an I/O register
   whose upper 16 bits read back as zero decodes 16 address bits.

Whatever fails once decoding is off, the address register is written back
before the failure is reported: every register an all-ones write reached
is put back. The command register is written back as found only once
both halves read as found; otherwise decoding stays off, and the device
answers at none of its memory or I/O addresses until a driver deals with
it. A write
the kernel's own checks refuse reaches nothing, so after a refused write
of the command register it holds what the write before left there. The
library is strict, as its
verifier noted: a 64-bit register whose high bits are hard-wired to zero
(a device that decodes fewer address bits than 64) reads back as no power
of two and is refused, after it is put back. No device the kernel meets
has been seen to do that; loosening it waits for one. The tests cover a
32-bit, a 64-bit (QEMU's NVMe controller's, 16 KiB at
`0xc000000000`), a prefetchable, two I/O (one with its upper 16 bits
hard-wired) and an unimplemented register, high bits hard-wired, a
reserved width, a register, a high half and a command register that do
not take their values back, decoding that does not turn off, a refusal
at each step, that no address register is ever written with decoding
on, and that decoding is never turned back on while a half holds
anything but what it held (a fake that watches every write of the
command register, for halves that do not take their values back and for
a refused putting back).

**The controller.** The kernel takes the first function the walk kept of
class 01, subclass 08, interface 02: mass storage, non-volatile memory,
NVM Express. Its first address register (MLBAR, with MUBAR its high
half: NVM Express 1.4, "PCI Header") holds the controller's registers.
The kernel sizes it, and refuses one that is not implemented, not memory,
at address 0 (the firmware did not place it) or larger than 2 MiB: the
registers take 4 KiB and the doorbells follow, 512 KiB more for the
65,536 queue pairs the specification allows at the narrowest stride, and
the device area never gives addresses back. It maps the whole of it with
`device::map`, uncached, and checks that the mapping took exactly the
table frames its place in the device area calls for (`pci::table_frames`)
and that each of its pages leads where it should. Under QEMU it is a
64-bit register at `0xc000000000`, 768 GiB, far beyond the map of
physical memory, which `device::map` accepts: it holds no memory and
shares no 2 MiB block with any. Then it turns memory decoding on in the
command register (bit 1), if it is not on already, and reads it back;
nothing else in the command register changes, bus mastering (bit 2)
included, which stays as the firmware left it. Then it reads, through the
mapping, CAP (two 32-bit reads, low half first), VS, CC and CSTS (NVM
Express 1.4, "Register Definition"), in that order, aligned 32-bit reads
as section 3, "Controller Registers", allows, none of them a register
whose read clears anything, and decodes them with the `bismuth-nvme`
library. It writes nothing to the controller.

**The line.** Under QEMU, in the `pci-devices` scenario:

`BISMUTH KERNEL NVME 0000:00:05.0 bar0=m64:0xc000000000 size=0x4000 version=1.4.0 entries=2048 contiguous=1 stride=4 timeout=7500ms pages=4096-65536 enabled=1 ready=1 fatal=0 frames=0 in-use=9`

where the controller is; its first address register as the firmware left
it, in the walk's notation, and the bytes it decodes; the version (VS);
from CAP the most entries an I/O queue may have (MQES, zero-based, plus
one), whether queues must be physically contiguous (CQR), the doorbell
stride in bytes (4 << DSTRD), the time to wait for ready to change (TO,
in 500 ms) and the smallest and largest memory page (2^(12 + MPSMIN),
2^(12 + MPSMAX)); from CC whether the controller is enabled (EN), or, for
a value the library does not decode, ` cc=<value>` in its place, as the
library's verifier advised against trusting what firmware leaves there;
from CSTS whether it is ready (RDY) and whether it has had a fatal error
(CFS); and the table frames the mapping took and the frames in use after
it. Where the block is mapped is left out: it follows from the device
area, and the longest line the fields can make must fit the kernel's
256-byte line (a test builds it). QEMU's monitor (`info pci`) gives the
register as `BAR0: 64 bit memory at 0xc000000000 [0xc000003fff]`, 16 KiB,
and gives the same when asked after the kernel has sized it and halted
at its last line (the `screen` disk booted by hand with the controller
added), so the register was put back; its `xp /8wx 0xc000000000` then
read `0x0f0107ff 0x00400820 0x00010400 0x00000000 0x00000000 0x00460001
0x00000000 0x00000001`, the line's registers;
the registers are the capture stored with the library
(`nvme/tests/data/qemu-registers.md`: CAP `0x00400820_0F0107FF`, VS
`0x00010400`, CC `0x00460001`, CSTS `0x00000001`), and the firmware's own
NVMe driver left the controller enabled and ready, as the capture says.
The mapping goes at `0xffff808000103000`, after bus 0's MiB, its four
pages in the device area's first last-level table, so it takes no frame;
the screen then goes 16 KiB further on, at `0xffff808000107000`, with the
same two frames. With no such function the kernel prints

`BISMUTH KERNEL NVME none: no function of class 01 08 02 among those the PCI walk kept`

and carries on; that is the line on QEMU's default machine, on
`pci-bridge`, and on `pci-host-bridge`, whose controller is behind a
host bridge the walk does not follow ("Other host bridges"). Those
machines have no reset line either.

**Resetting it.** Clearing CC.EN when it is 1 is a Controller Reset (NVM
Express 1.4, 3.1.5, CC, "Enable (EN)", and 7.3.2, "Controller Level
Reset"): the controller stops processing commands, deletes its I/O
queues, resets its admin queues and comes to an idle state, then clears
CSTS.RDY; while EN is 0 it processes no command and posts no completion.
`nvme::reset` reads CC and CSTS again and then, by what they say:

- EN 1, RDY 1, the firmware's state under QEMU: CC is written once,
  with what `Configuration::disabling` in the `bismuth-nvme` library
  gives of the value read: EN cleared, SHN (shutdown notification)
  cleared to `00b`, "no notification; no effect", and every other bit as
  read. AMS, MPS and CSS may only be changed while EN is 0, and changing
  IOSQES or IOCQES while I/O queues exist has undefined results (3.1.5),
  so the write that clears EN changes none of them; the reset then sets
  every field to its default itself. CC is read back, and must read EN
  0.
- EN 1, RDY 0: the controller is still being enabled, and clearing EN
  while RDY is 0 has undefined results (3.1.5, EN). The kernel first
  waits for RDY to read 1, within the same bound as below, then resets it
  as above; if RDY never reads 1, CC is not written.
- EN 0: nothing is written. With RDY 0 the controller is disabled
  already; with RDY 1 a reset begun before is still under way, and is
  waited for, as the specification's initialisation does first (7.6.1,
  step 2).

Then CSTS is read until RDY reads 0. CAP.TO is the worst case the
controller states for RDY to change either way after EN does, in 500 ms
(3.1.1, CAP, "Timeout (TO)"); QEMU's is 15, 7.5 s. Each wait is timed by
the reference clock the timer was calibrated against (the HPET, or the
interval timer without one: `controllers::Timekeeper`, which
`start_timer` returns and `kernel_main` keeps: the clock's place, rate
and counter, 96 bytes more of `kernel_main`'s frame as the stack
figures measure it) and is a counted loop as well, at most CAP.TO over
50 ns turns (`timing::wait` and `timing::turn_limit`, as in "Every wait
is bounded"). A wait reads CSTS at least once, even with CAP.TO 0. Fatal
status (CSTS.CFS) does not end a wait: a controller with it set should
be reset (10.5, "Controller Fatal Status Condition"), and the reset is
what clears it, so one the firmware left fatal is reset like any other.
Still set once RDY reads 0, it is an error: the specification's next
remedy, an NVM Subsystem Reset, is not the kernel's to try. A kernel
with no clock that works never gets this far: a timer it cannot measure
or that does not tick stops it, with its line, before the PCI walk
(`no-clock` and `timer-masked`), so the step takes the clock as an
argument and has no path without one.

**Not shut down.** A shutdown notification (CC.SHN) is for power being
removed: the specification's procedure deletes the I/O queues by command
first and then waits for CSTS.SHST to read complete (7.6.2, "Shutdown"),
and recommends against disabling a controller to shut it down. Taking a
controller over needs it idle and its queues gone, which the reset gives
without a command, and a controller that was shut down needs a
Controller Reset before it takes commands again (3.1.6, CSTS, "Shutdown
Status (SHST)"). So the kernel resets and does not notify.

**The admin queue registers.** AQA, ASQ and ACQ are not reset by a
Controller Reset (3.1.5, EN; 7.3.2) and may only be written while EN is
0. After the reset they still name the firmware's admin queues. The
kernel leaves them: with EN 0 the controller processes no command and
posts no completion, so it reads and writes nothing through them, and
bus mastering off forbids it any memory access besides; the bring-up
writes all three, as initialisation does before EN is set (7.6.1, step
3), and only then turns bus mastering back on and enables the
controller ("Bringing it up"): neither may come before those registers
hold queues of the kernel's own.

**Bus mastering.** The command register's bit 2: cleared, the
controller "is not allowed to issue any Memory or I/O Requests" (NVM
Express 1.4, 2.1.2, "Offset 04h: CMD - Command"). A disabled controller
processes no command, but the reset's rules cover commands and queues;
bus mastering off covers every access of the controller's own, those
included that the reset's words do not name, and interrupt messages,
which are memory writes too. So after the reset, and whatever the reset
gave, `found::stop_bus_mastering` writes the command register with bit
2 cleared, every other bit as read and the status half as zeros, and
reads it back; one already off is not written. It comes after the
reset, not before, so that the reset is not met by a controller whose
outstanding work can no longer reach memory; and it comes even after a
failed reset, so that a controller that would not be disabled can still
reach nothing. The bring-up turns it back on once the queue registers
hold the kernel's queues. Decoding is left on, so the registers still
answer.

**The reset's line.** Under QEMU, in the `pci-devices` scenario, right
after the controller's line:

`BISMUTH KERNEL NVME RESET 0000:00:05.0 was-enabled=1 was-ready=1 wrote=1 enabled=0 ready=0 fatal=0 waited=60us was-master=1 master=0 command=0x3`

CC.EN and CSTS.RDY as found; whether CC was written; CC.EN as read back
and CSTS.RDY and CSTS.CFS as the wait last read them; the time from the
wait's first reading of the clock, just after CC is read back (with
nothing written, just after CSTS is first read), to the reading of the
clock that begins the turn whose read of CSTS saw RDY 0, rounded up to
whole microseconds (`timing::wait` reads the clock first on each turn,
then asks the controller); bus mastering as found and as left; and the
command register as read back. Under QEMU the figure was 60 and 63 us on
the two boots read (the boot test's and the monitor's below). If the
first read of CSTS saw RDY 0, the figure spans two readings of the HPET
one after the other and no read of CSTS, which under emulation is of
that order, so the controller was very likely disabled by the first
read; how many reads it took is not on the line and was not checked. The boot test holds the figure from above only
to the controller's own bound, 7,500,000 us, which the kernel enforces
itself: a slower or busier host makes the figure larger, never the
outcome different. From below it is held to 1 us: rounded up, any tick
between the wait's first reading of the clock and its first turn gives
at least that, and the HPET ticks every 10 ns. Broken on purpose so that
the clock read 0 every time, the reset still went through under QEMU,
well before the wait could find the clock stopped, with `waited=0us`,
which a floor of 0 had let pass.

Not tested: which way the kept clock's counter moves. `Reference::keep`
(`kernel/src/controllers.rs`, which no host test builds) gives the reset
the clock's rate and counter, and nothing but this range guards the
counter. Broken on purpose to give the HPET the interval timer's 16-bit
down counter, the reset still went through under QEMU, with
`waited=594us`: each step of an up counter read as a step down, (65,536
− d) ticks of 10 ns for a true d, so every deadline timed by that clock
comes early, by a factor that depends on how far apart its reads are
(about ten on that boot). The range's top is not brought down to catch
it. Under emulation the figure is the host's time: a host that holds
QEMU's processor thread back during the wait's one turn adds
milliseconds (as the calibration's forced stalls did, in "Calibrating
the timer"), and the broken figure falls as the true one grows, the two
meeting at about 328 us, so no top below the controller's own bound
both catches the break and lets every loaded host through.

**What the firmware leaves, and what the reset leaves.** Under QEMU
the firmware leaves the controller's command register at `0x0007`, I/O
and memory decoding and bus mastering all on (QEMU's monitor, `xp /1wx
0xe0028004` read `0x00100007` without the reset), and leaves the
controller enabled and ready (CC.EN 1, CSTS.RDY 1) with the admin queues
its own NVMe driver set up, in memory the firmware owned (read under
QEMU: both queues lay in a region of boot-services memory). So memory
decoding was already on (`enable_memory` writes nothing; the sizing
turns decoding off and back on), and until the reset the controller
could start accesses of its own at whatever its left-over queues point
to; the kernel gives it no command, no doorbell write and no queue
memory, so nothing of the kernel's asks it to, and from the walk to the
reset it gives out no boot-services memory. After the kernel's step,
asked of QEMU's monitor with the kernel halted at its last line (the
`screen` disk booted by hand with the `pci-devices` controller added):
`xp /8wx 0xc000000000` read `0x0f0107ff 0x00400820 0x00010400
0x00000000 0x00000000 0x00000000 0x00000000 0x00000000`: CAP and VS as
before, CC (the sixth word) `0x00000000` and CSTS (the eighth)
`0x00000000`, EN and RDY 0, every field of CC at its default, as a
Controller Reset leaves it; `xp /4wx 0xc000000024` read `0x00010001
0x0e4c0000 0x00000000 0x0e4c1000`: AQA, ASQ and the low half of ACQ
still naming the firmware's two-entry admin queues, which the reset
leaves; `xp /1wx 0xe0028004` read `0x00100003`, the command register
with bus mastering off and I/O and memory decoding on, the status half
as before; `xp /2wx 0xe0028010` read `0x00000004 0x000000c0`, the
address register as the firmware left it; and `info pci` still gave
`BAR0: 64 bit memory at 0xc000000000 [0xc000003fff]`.

The rule, with the bring-up after the reset, is this. Once the reset's
line shows the controller disabled (`enabled=0 ready=0`) and bus
mastering off (`master=0`), the controller can reach no memory of the
firmware's from then on, whatever the bring-up gives: the bring-up turns
bus mastering back on only after AQA, ASQ and ACQ read back the kernel's
own frames, and gives the controller no address but those and the
Identify buffer, all three frames the tracker handed the kernel and the
driver keeps for good; the one other register that can name host memory
for the controller's own use, BPMBL, matters only with boot partitions,
and the controller memory buffer's and persistent memory region's
controls could make those addresses mean the controller's own memory;
a controller with any of the three is not brought up; on a failure after
that,
bus mastering is turned off again. So boot-services memory may be given out as far as this
controller goes once the reset's line shows `master=0`, whether the
`NVME ENABLE` and `NVME IDENTIFY` lines are error lines or not; what
must never happen is that the three frames are freed while the
controller may still use them, and they are never freed. If the reset
line is an error line, whatever it says of bus mastering decides, and
the bring-up is not tried (its line says `not tried`): bus mastering
turned off (or found off) still leaves the controller unable to reach
memory; bus mastering that could not be turned off leaves the old rule
standing, and boot-services memory must not be given out. The other
devices the firmware drove (the USB controller on `pci-devices`, among
them) are not looked at: whether they too reach into boot-services
memory is not established, and giving that memory out waits on them as
well.

**When it goes wrong.** Every failure is a line, `BISMUTH KERNEL NVME
ERROR: <ssss:bb:dd.f> ` and the reason, and the kernel carries on to the
screen: `its bus is not among the mappings the PCI walk kept`; `sizing
its first address register: ` and `there is no address register in slot
<n>`, `a 64-bit address register in its last slot, <n>`, `decoding did
not turn off for the sizing: the command register reads <value>`, `the
register at <offset> reads <value> after <value> was written back` (the
command register, or an address register's half, followed then by `, so
memory and I/O decoding were left off`), `the register at <offset> may
not be read back after <value> was written back, so memory and I/O
decoding were left off`, `the address register's read-back is not a size: low=<value> high=<value>`,
`the address register has a reserved width: low=<value> high=<value>` or
a refused access in the device area's words (`the register may not be
read at <offset>`, which a write gives too, or `the register is not
4-byte aligned at <address>`); `its first address register is not
implemented`, `... is not memory`, `... has no address`; `its register
block is larger than 2 MiB: <bytes>`; `its register block may not be
mapped: ` and the device area's reason, among them `the range overlaps a
device mapped before at <address>` for a block over a page the device
area mapped before, one of the walk's buses or the interrupt
controllers' or the HPET's pages ("Device memory"), `the record of device
mappings is full, ranges: <n>` and `the record of the kernel's table
frames is full, runs: <n>`; `its register block took <n>
table frames, not the <n> planned`; `turning memory decoding on: memory
decoding did not turn on: the command register reads <value>`; `its
registers may not be read: ` and the refusal. Each is tested on the
development machine; QEMU's machines give none. A mapping that fails part
way may have taken table frames, which the screen's line, after, counts
in use as they are. A failure here also means no reset is tried: the
controller and its bus mastering stay as the firmware left them, so
boot-services memory must still not be given out. The reset's error line
is `BISMUTH KERNEL NVME RESET ERROR: <ssss:bb:dd.f> `, what came of the
reset, `; ` and what came of bus mastering. Of the reset, if it went
well, `disabled in <n>us` after the kernel's own reset, `found disabled`
when EN and RDY were found 0 (nothing written, nothing waited for), or
`a reset found under way done in <n>us` when EN was found 0 and RDY 1;
otherwise one of: `still ready <n> ms after CC was
written: csts=<value>` (the wait after the kernel's own reset reached
CAP.TO), `a reset found under way not done within <n> ms, CC not
written: csts=<value>` (EN found 0 and RDY 1, and the wait for that
reset reached CAP.TO), `fatal status still set after CC was written:
csts=<value>` (fatal status set when found) or `fatal status set after
CC was written: csts=<value>` (not set when found); with EN found 0,
`found disabled with fatal status set, CC not written: csts=<value>`,
`found disabled, then fatal status set, CC not written: csts=<value>`
(RDY found 0, fatal status not set when found but set at the wait's
read) or `a reset found under way ended with fatal status set, CC not
written: csts=<value>` (RDY found 1); `CC reads <value> after <value> was written:
the reset did not take`, `enabled but not ready within <n> ms, so not
reset: csts=<value>`, `a register may not be read: ` and the refusal,
`CC may not be written: ` and `the register may not be written at
<offset>` or `the register is not 4-byte aligned at <address>` (nothing
was written), or `the clock failed: ` and the timer's words for it (`the
reference clock stopped: ...`, `a wait reached its bound of <n> turns`,
...), after `CC written; ` when the clock failed in the wait that follows
the write, so that the controller is being reset with the outcome
unseen. Of bus mastering, `bus mastering turned off: command=<value>`,
`bus mastering was off: command=<value>`, or `turning bus mastering off:
` and `bus mastering did not turn off: the command register reads
<value>` or a refused access. Each is tested on the development machine
over a fake controller, a fake clock and a fake function; QEMU's
machines give none. So is the order `nvme::take` keeps, which
`kernel/src/storage.rs` only wires to the hardware: every access of the
reset before the first to the command register, bus mastering turned
off after each way the reset can fail (every `ResetError` and each value
of its `wrote`), and the wait's timeout the one in the CAP read from the
controller.

**Bringing it up.** If the reset's line is not an error line (the
controller disabled, bus mastering off), `storage::read_controller`
takes three frames from the tracker, lends each to the controller as a
`dma::DeviceFrame` ("Memory the controller writes", below) and hands
`nvme::bring_up` the register block, the configuration space, the frames
and the clock. It follows NVM Express 1.4, 7.6.1, "Initialization":

1. A controller whose CAP has BPS (bit 45, boot partitions: 3.1.1) set
   is not brought up at all: nothing is read or written after the reset,
   and its bus mastering stays off. Such a controller can copy a boot
   partition into the host buffer BPMBL names (3.1.13 to 3.1.15); the
   copy is started by a write of BPRSEL and needs no EN; and BPMBL is
   not one of the registers the kernel writes, nor one a reset the kernel
   can be sure of making clears (with EN found 0 the reset writes
   nothing), so it may still name the firmware's buffer when bus
   mastering comes back on. Its line is `it supports boot partitions,
   which the kernel does not, so it is not brought up`, and the state it
   gives is bus mastering off. A controller whose CAP has CMBS (bit 57,
   a controller memory buffer) or PMRS (bit 56, a persistent memory
   region) set is refused the same way, before anything is read or
   written (`it has a controller memory buffer a reset may leave
   enabled, so it is not brought up`, or `a persistent memory region`,
   or both): with its memory space enabled, addresses the host supplies
   that fall within its controller address range reference the
   controller's own buffer or region, not host memory (3.1.16, CMBMSC,
   CMSE; 3.1.23, PMRMSC, CMSE), and those control registers are not
   reset by a Controller Reset (7.3.2; CMBMSC not by a Function Level
   Reset either), so a setting the firmware left would make ASQ, ACQ
   and PRP1 name something other than the kernel's frames. The kernel
   reads neither register. QEMU's controller has neither (CAP's high
   half `0x00400820`, bits 56 and 57 clear). A limit that was there
   before this step: the kernel resets the controller (`take`) before it
   looks at CAP.BPS, and 8.13.1 says the host shall not reset the
   controller while a boot partition read is in progress; a read the
   firmware left running would be met by that reset. QEMU's controller has BPS 0 (CAP
   `0x00400820_0F0107FF`). Then the function's first 256 bytes are read,
   a dword at a time, and its capability list walked with the
   `bismuth-pci` reader (`found::messages`): MSI and MSI-X must both be
   off, every capability of each kind counted, any one on meaning on, or
   nothing is written. CAP must allow 4 KiB pages (MPSMIN to MPSMAX, 3.1.1) and the
   NVM command set (CSS bit 37), and CSTS must read RDY 0 and CFS 0, the
   reset complete (step 2).
2. AQA is written with 64 submission and 256 completion entries,
   zero-based (`0x00ff003f`), ASQ and ACQ with the two queue frames'
   physical addresses, each as two aligned 32-bit writes, low half
   first; each register is read back and must hold what was written
   (step 3; 3.1.8 to 3.1.10, written only while EN is 0; section 3
   allows aligned 32-bit accesses). The queues fill a frame each: 64
   entries of 64 bytes, 256 of 16.
3. Bus mastering is turned on, with Interrupt Disable (command register
   bit 10) in the same write, every other bit as read and the status
   half zero, and read back (`found::start_bus_mastering`). This is the
   first point at which it is safe: before it, ASQ and ACQ named the
   firmware's queues in boot-services memory. From it, of the registers
   in which NVM Express 1.4 has the host give the controller a memory
   address, ASQ and ACQ (3.1.9, 3.1.10) hold the kernel's frames, just
   read back; BPMBL (3.1.15) is not used, the controller having no boot
   partitions (step 1); no I/O queue exists after the reset and no
   command is outstanding, so no PRP names anything; and MSI and MSI-X
   are off, so their address registers, whatever they hold, are not
   used. The controller memory buffer and persistent memory region
   registers name no host memory for the controller to write, but their
   memory space control registers redirect host-supplied addresses into
   the controller's own memory (3.1.16, 3.1.23) and outlast a Controller
   Reset (7.3.2), which is why a controller with either is not brought up
   (step 1); and a host memory buffer is given only by a Set Features
   command, which the kernel does not send and which does not outlast a
   reset (8.9, as the verifier read it; not read here). So every address
   the controller holds is one of the kernel's frames, and means host
   memory. It comes before EN, so
   that an enabled controller never meets bus mastering off on its way
   to its admin queues.
4. CC is written with round robin arbitration, 4 KiB pages (MPS 0), the
   NVM command set, 64-byte and 16-byte entries and EN 0
   (`0x00460000`), read back, then again with EN 1 (`0x00460001`), read
   back (steps 4 and 5; 3.1.5: AMS, MPS and CSS set before EN; EN set
   from 0 while RDY is 0). CSTS is read until RDY is 1, within CAP.TO by
   the clock, a counted wait as the reset's (step 6; 3.1.6, RDY);
   fatal status once ready is an error.
5. One Identify command, CNS 01h (step 7; 5.15), goes in slot 0 of the
   submission queue, its data pointer PRP1 the buffer frame with offset
   0 and PRP2 0 (5.15.1: the buffer is one 4096-byte page, so no list;
   4.3), its command identifier from the library's bookkeeping; then the
   tail doorbell (1000h, with CAP.DSTRD's stride: 3.1.24) is written
   with 1. The completion queue's slot at the head is read, its last
   dword first, until its phase tag is new (4.6: the phase tags are 0
   before EN is set, the frame having been zeroed, and the first pass
   posts 1), CSTS read between two empty turns for fatal status, within
   CAP.TO by the clock: the specification gives a command no time limit,
   and the controller's own bound for ready is the one used. The head
   doorbell (1004h) is then written with the new head, 1, whatever the
   entry, so the slot is given back (3.1.25). The entry must be the
   command's: its SQ identifier 0, its command identifier one
   outstanding, its SQ head pointer between the head last reported and
   the tail (4.1, 4.6; `bismuth_nvme::queue::Pair::poll`), and its
   status success (4.6.1). Only then, with no command outstanding, is
   the buffer read.

No interrupt can arrive, and the kernel takes none: the admin completion
queue is always on vector 0 (3.1.10), but pin interrupts are disabled
in the command register (2.1.2, Interrupt Disable: it "does not have
any effect on MSI or MSI-X operation"), and MSI and MSI-X were found
off and are not turned on, so the controller has no way to signal one;
INTMS is not used. The wait is a poll.

**The lines.** Under QEMU, in the `pci-devices` scenario, after the
reset's line:

`BISMUTH KERNEL NVME ENABLE 0000:00:05.0 msi=none msix=0 asq=0x109000 acq=0x10a000 data=0x10b000 aqa=0xff003f command=0x407 cc=0x460001 ready=1 fatal=0 waited=8us in-use=12`

`BISMUTH KERNEL NVME IDENTIFY 0000:00:05.0 model="QEMU NVMe Ctrl" serial="bismuth0" firmware="11.1.0" replaced=0 namespaces=256 max-transfer=524288 waited=52us left=enabled`

The first gives the interrupt messages as found (QEMU's controller has
MSI-X, off as the firmware leaves it, and no MSI), the frames' physical
addresses, AQA, the command register with bus mastering on, CC and
CSTS as read back, the wait for ready (8 and 12 us on the two boots
read) and the frames in use with the three taken; the second the model
(MN), serial (SN) and firmware revision (FR), trimmed of their trailing
spaces and with every byte outside 20h to 7Eh, and the double quote,
shown as `?` (`bismuth_nvme::printable`; 1.5: ASCII strings hold only
20h to 7Eh), how many bytes of the three strings were shown as `?`
(`replaced=`: 0 for strings written as the specification asks, 68, all
of them, for a buffer the controller never wrote), the namespaces (NN),
the largest transfer (2 ^ MDTS pages
of 2 ^ (12 + MPSMIN) bytes, Figure 247: `none` for MDTS 0, `2^<n>` past
64 bits), the wait for the completion (52 and 57 us), and the state
left. QEMU 11.1.0's documentation for its NVMe device gives the model's
default as `QEMU NVMe Ctrl`, the firmware version's as QEMU's own
version and `mdts` as 7, which is 512 KiB with 4 KiB pages; its monitor
(`info qtree`) gave `serial = "bismuth0"`, `mdts = 7` and `model` and
`firmware-version` empty, so the defaults; `info version` gave 11.1.0.
NN 256 is not in that documentation: it is what the controller wrote,
and the monitor read the same 256 at byte 516 of the buffer.

**What the boot test holds them to.** The CI workflow runs Ubuntu
24.04's QEMU, 8.2.2 (its package `qemu-system-x86`, version
`1:8.2.2+ds-0ubuntu1.*`, as `packages.ubuntu.com` and Launchpad list it),
not the 11.1.0 these lines were read with, so a field that QEMU sets by
default is held only to what does not depend on its version. QEMU
8.2.2's documentation of its NVMe device (`docs/system/devices/nvme.rst`
at its `v8.2.2` tag) lists `mdts` (default 7) and `msix_qsize`, but no
`model` or `firmware-version` parameter and no default model string;
11.1.0's lists all three. So:

- What the kernel chose or requires is expected exactly: AQA
  (`0xff003f`), CC (`0x460001`), `ready=1 fatal=0`, the command register
  (`0x407`: the reset's line already holds `0x3`, and the kernel adds bus
  mastering and Interrupt Disable; that 8.2.2's controller takes
  Interrupt Disable was not established, and one that did not would give
  an error line, which should fail), `left=enabled`, and the frames in
  use.
- What the test gives on QEMU's command line is expected exactly:
  `serial="bismuth0"`, and the largest transfer, 524288, since the test
  now gives `mdts=7` as well (both versions' documentation list the
  parameter; the controller's line already holds its pages from 4 KiB).
- QEMU's own defaults are held to a form: the model and the firmware
  revision to any double-quoted printable string that fits their fields
  (`[str:40]`, `[str:8]`; the string is QEMU's version under 11.1.0,
  so a version can never be expected), with `replaced=0` exact, which a
  buffer full of zeros or of what was there before cannot give, though
  forty question marks of its own could; NN to at least 1 (one namespace
  is attached; neither version's documentation gives NN); MSI and MSI-X
  each to `none` or `0` (`[none|0]`), absent or off, which is what the
  kernel requires: under 11.1.0 MSI is absent and MSI-X off, and what
  8.2.2's controller lists was not established (its documentation names
  only MSI-X vectors).
- The addresses are any address, and the waits from 1 us to CAP.TO's
  7.5 s, which the kernel enforces itself, so that a loaded host cannot
  fail them.

The host tests of both lines stay exact: they use the fake controller,
not QEMU. Not checked under 8.2.2 itself: no boot was made with it here.

**What the monitor read.** With the `screen` disk booted by hand with
the `pci-devices` controller added and the kernel halted at its last
line (its lines the same as above, waits apart): `xp /8wx
0xc000000000` read `0x0f0107ff 0x00400820 0x00010400 0x00000000
0x00000000 0x00460001 0x00000000 0x00000001`: CAP and VS as before, CC
`0x00460001` and CSTS `0x00000001`, enabled and ready without fatal
status; `xp /4wx 0xc000000024` read `0x00ff003f 0x00109000 0x00000000
0x0010a000` and `xp /2wx 0xc000000030` read `0x0010a000 0x00000000`:
AQA, ASQ and ACQ the line's; `xp /1wx 0xe0028004` read `0x00100407`:
the command register with I/O and memory decoding, bus mastering and
Interrupt Disable on, the status half as before; `xp /1wx 0xe0028040`
read `0x00408011`: MSI-X at 40h, its control word `0x0040`, off. In the
frames: slot 0 of the submission queue read `0x00000006` (Identify,
identifier 0), PRP1 `0x0010b000` at byte 24 and CDW10 `0x00000001`;
slot 0 of the completion queue `0x00000000 0x00000000 0x00000001
0x00010000` (SQ head 1, SQ identifier 0, identifier 0, phase tag 1,
status 0); the buffer's bytes 4 to 23 `bismuth0` and twelve spaces, and
bytes 512 to 519 `0x66 0x44 ... 0x00000100` (SQES, CQES, NN 256).
`info pci` still gave `BAR0: 64 bit memory at 0xc000000000
[0xc000003fff]`.

**The state it is left in.** On success: enabled and ready, with the
kernel's admin queues, the submission queue's tail and head at 1 and
the completion queue's head at 1 (the doorbells written so), the next
completion expected in slot 1 with phase tag 1, no command outstanding,
bus mastering on and pin interrupts off. The driver keeps for good, in
its own record (`storage::driver`, a `LendOnce` static taken by
`kernel_main` with the other records, "Records that live for the whole
run"), the register block's mapping, the queues' bookkeeping
(`bismuth_nvme::queue::Pair`) and the three frames; the first read
makes its I/O queues with admin commands on these queues ("The first
read", below, which says the state it is left in after that). It was not
disabled again: an enabled controller with the kernel's queues is what
that step needs, and disabling it would only have it enabled again.

**Memory the controller writes.** Until this step only the kernel wrote
the memory it owns; now the controller reads the submission queue and
writes the completion queue and the buffer at times the kernel does not
control. `kernel/src/dma.rs` holds the one shape for that: a
`DeviceFrame` takes the frame's token from the tracker (`frames::Frame`,
neither `Copy` nor `Clone`) and never gives it back, so nothing else in
the kernel can lend that frame and it is never freed. `DeviceFrame::lend`
checks the frame as usable memory inside the map's reach with
`Physical::usable_words`, zeroes it with volatile stores through the
pointer, reads every word back and refuses the frame unless all read 0
(the driver's line then says `a frame for its admin queues did not read
back as zero at <address>`; that frame and those not lent yet go back to
the tracker, and a frame lent before it stays in use for good), and
keeps only the map's address. The read-back is what makes a missing
clearing visible: the `nvme-stale-frames` scenario fills the frames
first with stale completion entries, and without the clearing the
read-back refuses the first frame and the scenario fails. The admin check alone can miss the removal of both
clearing and read-back. QEMU can write the Identify data and completion
before the first poll. The I/O check below looks before the controller
can write those frames. A host regression in
`kernel/src/physical.rs` now calls the real `DeviceFrame::lend` with a
real tracker token and an owned, aligned 4096-byte allocation filled
with nonzero bytes. Its private test map substitutes that allocation
for one usable physical frame; it inspects every settled byte before
any device writes, independently of the lender's read-back. Removing
both loops, or narrowing both to the first completion entry, fails
this test on the untouched bytes. This does not prove DMA ordering,
hardware coherency, read-back failure on faulty memory, or that the
storage driver routes every queue through the lender.

From then on the frame is reached only by aligned volatile 32-bit
loads and stores through a raw
pointer, which the compiler makes exactly once each, in program order
with the register accesses, so no Rust reference to memory the
controller may be writing is ever alive. A submission entry is written
as sixteen such stores before the tail doorbell's store, and x86 does
not reorder a store with an earlier one (from memory, Intel's manual,
volume 3, "Memory Ordering"), so the entry is in memory when the
controller is told of it; the device's reads are coherent with the
processor's caches under QEMU (from memory as well). A completion entry
is read its last dword first: a controller that writes an entry in
several writes updates the phase tag last (4.6), so the rest, read
after a new phase tag, is the new entry's. That also rests on the
processor not reordering its own loads of that memory, so that the
load of DW3 is made before those of DW0 to DW2 (x86 does not reorder a
load with an earlier one to write-back memory: from memory, Intel's
manual, volume 3, "Memory Ordering"; not checked). The order is
`nvme::read_completion`'s, host-tested against a fake that writes an
entry one dword at a time between the kernel's reads; the memory side
(`storage::AdminFrames`) gives one dword of one slot, one volatile load. The one reference,
`DeviceFrame::settled`, is an `unsafe fn` whose caller promises the
device no longer writes the frame; `nvme::identify` takes it only once
the completion has been matched to the Identify command and the
bookkeeping holds no command outstanding, since the controller writes
host memory only for a command's data, for a completion entry (to the
completion queue) and for an interrupt message (none can be sent).
That the command's data is in memory by the time its completion entry
is seen is a premise, not a check: NVM Express 1.4 does not say so; it
follows from PCI Express's ordering of a device's posted writes, which
holds only if the completion's write does not carry Relaxed Ordering,
and the kernel neither reads nor clears the function's Enable Relaxed
Ordering bit (ERO, bit 4 of PXDC at PXCAP + 8h, which NVM Express 1.4
itself defines in 2.5.4: set, the function may use Relaxed Ordering
for writes that do not need strong ordering). Under QEMU it is taken
to hold. It is a stated limit of this step, to be settled (by reading,
and if need be clearing, that bit) before a second device or real
hardware. From
then the buffer is not the controller's, and every byte of it is still
treated as untrusted: the strings are bounded by their fields and made
printable, NN and MDTS are numbers printed as they are, MDTS worked out
without overflow.

**Physical addresses.** The address written into ASQ, ACQ and PRP1 is
the frame's token's: the tracker works on the physical addresses the
firmware's memory map lists, the map of physical memory reaches each at
its base plus that address, and QEMU's `q35` machine as the boot test
starts it has no IOMMU, so the controller's memory requests reach
those physical addresses unchanged. With an IOMMU (Intel VT-d's DMA
remapping, which QEMU adds with `-device intel-iommu`) the controller
would be given I/O virtual addresses that the IOMMU's tables translate,
and the kernel would have to map these frames there, or find
translation off, before giving them out: a limit of this step, not
checked (the DMAR table is not read).

**When it fails.** Each failure is a line, `BISMUTH KERNEL NVME ENABLE
ERROR: <ssss:bb:dd.f> ` or `BISMUTH KERNEL NVME IDENTIFY ERROR:
<ssss:bb:dd.f> `, the reason, `; ` and the state left, and the kernel
carries on to the screen. What is undone depends on how far it got:
nothing, if bus mastering was never turned on (`left disabled, bus
mastering off, as the reset left it`: the messages on, no 4 KiB pages,
no NVM command set, not idle, a queue register that does not take its
value); bus mastering turned off again, if it was on but EN was not
written (`left disabled, bus mastering turned off again`); and, once
EN was written and accepted (never ready, fatal status, a clock
failure, a CC that does not read back EN, or any
failure of the command: no completion within CAP.TO, fatal status while
waiting, an error status, a completion for a command not sent, from
another queue or past the tail), the controller reset again with
`nvme::reset` and its bus mastering turned off, as at the first reset,
and that reset's own line printed after (`reset again in <n>us, bus
mastering turned off`; `found disabled, CC not written again` when the
second reset finds EN 0, as after a CC that did not take EN; or that it
was not reset again). A write of CC with EN that is refused writes
nothing, so it counts as bus mastering only. The bookkeeping of the
queues is made before any frame is taken, so its refusal, which the
constants rule out, takes none (`its admin queues' sizes were refused,
64 and 256 entries`). A timeout with
the controller enabled therefore never frees the queues: it is disabled
and its bus mastering turned off first, and the frames are kept for
good all the same. "Could still write" means here: the controller
holds the frame's address (in ASQ, ACQ or a command it was given) and
may master the bus, or might again; since the kernel cannot show that
a controller which failed has forgotten an address, it frees none. The
reasons' words: `reading its interrupt messages: ` and the
configuration space's reason (`its capability list is refused at
<offset>`, `its configuration space reads as no function`); `an
interrupt message is on, so nothing was written: msi=<..> msix=<..>`;
`its memory pages do not include 4096 bytes: <min>-<max>`; `it does
not support the NVM command set`; `not idle after the reset:
csts=<value>`; `the register at <offset> reads <value> after <value>
was written`; `turning bus mastering on: bus mastering did not turn on
with pin interrupts off: the command register reads <value>`; `not
ready <n> ms after CC.EN was written: csts=<value>`; `fatal status
once ready: csts=<value>`; `CC.EN written; the clock failed: ` and the
timer's words; and for the command `no completion within <n> ms:
csts=<value>`, `fatal status while waiting for its completion:
csts=<value>`, `completed with an error: sct=<..> sc=<..> dnr=<0|1>
m=<0|1>`, `a completion for a command not sent`, `a completion from
another queue` or `a completion past the submission queue's tail`,
each with `: sqid=<..> cid=<..> sqhd=<..>`, refused register or
doorbell accesses in the device area's words, and the clock's. Frames
that cannot be had give `no free frame for its admin queues and
buffer` (those taken given back) or `a frame for its admin queues may
not be lent at <address>`; a reset that failed gives `not tried: the
reset did not leave it disabled with bus mastering off`. Each is tested
on the development machine over a fake controller whose memory side
consumes the submission queue and posts completions; QEMU's machines
give none.

**The first read.** Once the bring-up has left the controller enabled
with the kernel's admin queues (its `IDENTIFY` line not an error line),
`storage::read_controller` reaches the fourth step through
`storage::bring_up`, which calls `storage::read_disk`, which runs
`disk::read`
(`kernel/src/disk.rs`, no hardware code, tested through `xtask`): it
finds the first active namespace, makes one I/O queue pair, reads the
disk's partition table with the `bismuth-gpt` reader and prints it.
Every command goes through `disk::send`, as the Identify Controller
command did: placed with the pair's bookkeeping, written into its slot
as sixteen volatile stores, the tail doorbell rung, the completion
queue's head slot polled with `nvme::read_completion` (status dword
first) and CSTS read between two empty turns for fatal status, within
CAP.TO by the clock; the head doorbell is written with the new head
whatever came, and the entry must be the command's, successful, with
nothing outstanding after it. One command at a time: neither pair ever
has two, and never both one.

**The namespace.** Identify with CNS 02h and NSID 0 gives the active
namespace list into the admin buffer (NVM Express 1.4, 5.15.2.3: up to
1,024 identifiers in increasing order, the rest zero), and its first
identifier is taken; one above NN, or FFFFFFFEh or FFFFFFFFh, is
refused. CNS 02h is a revision 1.1 value (5.15.1, the note under Figure
244, says to send a controller only the values of its revision), so a
controller whose VS is below 1.1 is refused before anything is sent.
Then Identify with CNS 00h for that identifier (5.15.2.1: an inactive
one gives zeros). From its data (Figure 245) the kernel takes NSZE, the
size in blocks, and refuses 0; NCAP, printed only, since a read
allocates nothing; FLBAS bits 3:0, the format in use, refused if it is
not below NLBAF's count (zero-based); and that format (Figure 246),
whose LBADS must be 9 or 12, 512 or 4096 bytes, the two the GPT reader
takes (0 means the format is not available), and whose MS must be 0.
With metadata at the end of each block (FLBAS bit 4) a plain read would
hand the reader blocks with metadata inside; with metadata in a buffer
of its own, the controller would write it where the Metadata Pointer
names, which the kernel leaves 0 (Figure 105: MPTR "is valid only if
the command has metadata that is not interleaved with the logical block
data"). DPS bits 2:0 must be 0: no protection information. The
kernel reads these fields as the 1.4 text defines them, and refuses what
1.4 reserves where a later revision could give it a meaning that changes
a read: more than 16 formats (NLBAF above 15; Figure 245 allows at most
16), any of FLBAS bits 7:5, any of bits 31:26 of the format in use
(Figure 246) and any of DPS bits 7:4, all reserved in 1.4. A later
revision uses FLBAS bits 6:5 as the format index's high bits (the
verifier's recollection, not in the 1.4 text), so without these refusals
a controller of that revision could name a format with metadata that
bits 3:0 alone read as a plain one. Looked at and left: NSZE and NCAP
are whole 64-bit counts with nothing reserved, and any NSZE is a size the
GPT reader and the kernel's check of each run handle; RP (Figure 246, bits 25:24) only
ranks performance; MC and DPC say what the namespace could support, not
what it is formatted with, so their reserved bits change no read; DPS
bit 3 says where protection information goes, which matters only with
it enabled, which is refused. Each
refusal is a line of its own, and the controller is left enabled with
its admin queues: nothing is outstanding and it was given no new
address. The buffer is read through the same bounded reference as the
Identify Controller data, only after the completion and with nothing
outstanding, under the same premise about the order of the device's
writes ("Memory the controller writes").

**The I/O queues.** Their bookkeeping first (a `Pair` with identifier
1, so that its refusal takes no frame), a frame each: 64 submission and
256 completion entries, or as many as CAP.MQES allows if fewer (3.1.1).
Then three frames from the tracker, lent as `dma::DeviceFrame`s exactly
as the admin queues' are (zeroed and read back): the submission queue,
the completion queue and the buffer the reads go to. Then, on the admin
queues: Set Features, Number of Queues (FID 07h), one of each asked
for. The text requires it: 5.3 and 5.4 say a queue's identifier "shall
not exceed the value reported in the Number of Queues feature", 5.21.1.7
that the feature "shall only be issued during initialization prior to
creation of any I/O Submission and/or Completion Queues", and 7.6.1
puts it at step 8, before the queues are created at steps 9 and 10; a
Controller Reset deletes the I/O queues (7.3.2), so none exists when it
is sent. The counts granted, NSQA and NCQA in DW0, zero-based, at least
one each, are printed. Then Create I/O Completion Queue (5.3: QID 1,
QSIZE zero-based, PC 1 with PRP1 the frame at offset 0, IEN 0 and IV 0:
no interrupt, the kernel polls), then Create I/O Submission Queue (5.4:
QID 1, PC 1, CQID 1, QPRIO 00b, which only weighted round robin uses and
CC does not select). Each queue is one page, so PC is always 1; QEMU's
CAP.CQR is 1, which would refuse PC 0. CC.IOSQES and IOCQES were set to
64 and 16 bytes at the enable, as 5.3 requires before a completion queue
is created ("before initializing the CC.IOCQES field" is an Invalid Queue
Size).

**The reads.** The reader (`bismuth_gpt::Reader`, for a disk of NSZE
blocks of the namespace's size, taking entry arrays of up to 16 KiB)
asks for runs of blocks: block 0, the primary header in block 1, the
backup header where the primary says (or the last block) and its array,
then the primary's array. Each run is checked to end inside the
namespace and to fit the kernel's copy before anything is sent, though
the reader's own checks already keep it there. It is read with Read
commands (6.9; Figure 346: opcode 02h): NSID the namespace, SLBA in CDW10
and CDW11, NLB zero-based in CDW12 bits 15:0, PRINFO, FUA, LR and DSM 0,
PRP1 the I/O buffer at offset 0, PRP2 0. One page a read, 8 blocks of
512 bytes or one of 4096: PRP2 "is reserved if the data transfer does not
cross a memory page boundary" (Figure 105), and a transfer of at most a
page from a page-aligned PRP1 crosses none, so neither a second entry
nor a PRP list (4.3) is needed. The controller's largest transfer
(MDTS, Figure 247) bounds a read too; with 4 KiB pages it is at least
8 KiB (MDTS 1 is two pages of CAP.MPSMIN, which the bring-up held to
4 KiB), so it never does here, but a smaller one makes the reads smaller
and one below a block is refused. After each completion, with nothing
outstanding on either pair, the frame's bytes are copied into the copy
at the run's offset, through the bounded reference, and once the run is
whole it is handed to the reader. A sound table takes eleven reads:
block 0, the two headers, and four of a page for each 16 KiB array.

**The copy.** The reader takes a run as one slice, and a 16 KiB array
would span four frames that need not lie side by side, so the blocks are
copied out of the device's buffer into the kernel's own 16 KiB: a
`LendOnce` static of zeros in `storage.rs` (zeroed data, which takes
loaded pages and no byte of the file), taken by the step itself rather
than by `kernel_main`, since nothing else uses it; a second request
would print `BISMUTH KERNEL GPT ERROR: <ssss:bb:dd.f> the kernel's copy
of the table was lent before`, which no boot reaches. Every byte in it
came from the disk and is untrusted: the reader holds the lengths,
counts and block numbers to the disk, as its own documents say; the
kernel holds each run to the namespace and the copy again; at most 16
partitions are printed, then one line for the rest; and a name is its 36
UTF-16 units up to the first zero, each character other than a space to
a tilde, and the double quote, shown as `?` (`disk::printable`).

**The lines.** Under QEMU, in the `pci-devices` scenario, after the
`IDENTIFY` line:

`BISMUTH KERNEL NVME NAMESPACE 0000:00:05.0 id=1 blocks=2048 capacity=2048 block=512`

`BISMUTH KERNEL NVME IO 0000:00:05.0 granted=64,64 sq=0x10c000 cq=0x10d000 data=0x10e000 entries=64,256 in-use=15`

`BISMUTH KERNEL GPT 0000:00:05.0 copy=primary mbr=protective disk=B15A0001-2026-4E93-9A51-001122334455 entries=128 used=3 primary=ok backup=ok`

`BISMUTH KERNEL GPT PARTITION 0000:00:05.0 index=0 type=B15A7001-0001-4000-8000-4249534D5554 first=64 last=575 name="bismuth boot"`

and the same for entries 1 and 3 (`name="?n?code ?3?"` for the last,
written as `Ünïcode "3"`), then the step's last line:

`BISMUTH KERNEL NVME LEFT 0000:00:05.0 reads=11 kept=6; left enabled with its admin queues and I/O queue pair 1, nothing outstanding`

The namespace's identifier, size, capacity and block size; the queues
granted, the I/O frames' physical addresses, each queue's entries and
the frames in use with the three taken (12 before, 15 after); the copy
of the table used, what block 0 holds (`protective` or `hybrid`), the
disk's GUID in its text form, the header's entry count, the entries
used, and for each copy `ok` or a word for what was wrong with it
(`header-checksum`, `entry-checksum`, `signature`, `alternate`,
`overlap:<i>,<j>` and the rest, one for each of the reader's refusals),
with ` alternate=<word>` when the copy where the primary said could not
be used; each partition's index, type GUID, first and last block and
name; and the Read commands that completed and the frames the
controller was given, kept for good. With no table, the `GPT` line is
`BISMUTH KERNEL GPT <ssss:bb:dd.f> none: ` and `block 0 is blank`,
`block 0 has no MBR marker`, `block 0 holds an MBR with no GPT record`
or `both copies are damaged: primary=<word> backup=<word>
backup-lba=<n>`, and the kernel carries on. The disk is the boot test's
own (`xtask/src/gpt_image.rs`): 1 MiB of 512-byte blocks with three
partitions in entries 0, 1 and 3, written there with a CRC of its own
and checked by a round trip through the `bismuth-gpt` reader; its type
GUIDs are made up, none an EFI system partition, so the firmware does
not try to boot from it.

**What the firmware does to a damaged table.** The `nvme-gpt-backup`
scenario gives the controller that image with one bit of the primary
header's checksum turned over. Writable, the image was the sound one,
byte for byte, after the boot, and the kernel found the primary sound:
QEMU's firmware had written the primary header back from the backup
before the kernel ran (the UEFI specification has firmware restore a
damaged copy from the good one: from memory, not reread here). So the
scenario's drive is read-only (`readonly=on`): QEMU then printed `aio
failed: Operation not permitted` three times on that boot, the
firmware's writes refused, and the kernel read the damaged primary and
used the backup: `copy=backup ... primary=header-checksum backup=ok`,
seven reads (block 0, block 1, the backup's header and its array). The
kernel never writes the disk. `nvme-no-table` gives a blank 1 MiB, read
only as well: `none: block 0 is blank`, one read.

The `nvme-4k` boot gives the same controller a read-only disk rebuilt
from `gpt/tests/data/sfdisk-4096.bin`. The independent `sfdisk` dump in
`gpt/tests/data/sfdisk.md` gives the expected disk ID and both partitions.
Each Read takes one 4096-byte block. Block zero, two headers and four
blocks per entry array still take eleven reads.

**What the boot test holds them to.** Exactly where the kernel or the
image decides: the blocks (2048 of 512 bytes, or 256 of 4096 bytes on
`nvme-4k`, which sets both logical and physical block sizes), the
queues' entries (the kernel's, from CAP, which the controller's line
already holds), the table and its partitions (the image's), the reads,
the frames kept and the state left, and the frames in use. To a range
where the value is QEMU's own: the namespace's identifier (any but the
two reserved), its capacity (1 to its size), the queues granted (1 to
65,535 each). The addresses are any. QEMU 11.1.0 gave the values above;
QEMU 8.2.2, the CI's, was not run here, and that it takes
`logical_block_size` on the `nvme` device and `readonly=on` for its
drive is from memory, not established.

**What the monitor read, after the first read.** With the `screen` disk
booted by hand with `pci-devices`' controllers and a copy of its image,
the kernel halted at its last line (its lines the same as the boot
test's, waits apart): CAP, VS, CC and CSTS, AQA, ASQ and ACQ as after
the bring-up (`0x00460001`, `0x00000001`; `0x00ff003f`, `0x00109000`,
`0x0010a000`) and the command register `0x00100407`. In the admin
submission queue, slots 1 to 5: `0x00010006` (Identify, identifier 1),
NSID 0, PRP1 `0x0010b000`, CDW10 2; `0x00020006`, NSID 1, the same PRP1,
CDW10 0; `0x00030009` (Set Features), CDW10 7, CDW11 0; `0x00040005`
(Create I/O Completion Queue), PRP1 `0x0010d000`, CDW10 `0x00ff0001`,
CDW11 `0x00000001` (PC, IEN 0, IV 0); `0x00050001` (Create I/O
Submission Queue), PRP1 `0x0010c000`, CDW10 `0x003f0001`, CDW11
`0x00010001` (PC, CQID 1); PRP2 0 in each. In the admin completion
queue, slots 0 to 5: SQ head 1 to 6, SQ identifier 0, identifiers 0 to
5, phase tag 1, status 0, and DW0 `0x003f003f` in slot 3, 64 of each
queue granted. In the I/O submission queue: slot 0 `0x00000002` (Read,
identifier 0), NSID 1, PRP1 `0x0010e000`, PRP2 0, SLBA 0, CDW12 0 (one
block); slot 1 SLBA 1; slot 2 SLBA `0x7ff`, the last block; slot 3 SLBA
`0x7df` (2015) with CDW12 7, eight blocks; slot 10 SLBA `0x1a` (26),
CDW12 7. In the I/O completion queue, slots 0 to 10: SQ head 1 to 11, SQ
identifier 1, identifiers 0 to 10, phase tag 1, status 0; slot 11 still
zero. The admin buffer held the Identify Namespace data: NSZE, NCAP and
NUSE `0x800`, bytes 24 to 29 `0x34 0x07 0x00 0x03 0x1f 0x00` (NSFEAT,
NLBAF 7, so eight formats, FLBAS 0, MC, DPC, DPS 0), LBAF0 `0x00090000`
(512-byte blocks, no metadata) and LBAF1 `0x00090008` (the same with 8
bytes of metadata, a format QEMU lists but the namespace is not in).
The I/O buffer's first 16 bytes were zero: the last read was the
primary array's last page, entries 96 to 127, unused. The doorbells, which the host should not read
(3.1.24), read 0 from the monitor, so they say nothing of the values
written. QEMU 11.1.0 (`info version`).

**The state it is left in, after the first read.** On success: enabled
and ready, with the kernel's admin queues and I/O queue pair 1, no
command outstanding on either, bus mastering on and pin interrupts off;
the admin pair's tail, head and completion head at 6 (the Identify
Controller command and five more), the I/O pair's at 11, the phase tags
expected 1 on both. The driver's record keeps the I/O pair's frames and
bookkeeping beside the admin queues' (`storage::Driver::io`), six frames
in all, never freed. A refused namespace leaves it enabled with its
admin queues only, no frame taken; frames that cannot be had (`no free
frame for its I/O queues and buffer`, or one that does not read back as
zero, or may not be lent) the same, with the frames not lent given back.

**Which addresses the controller holds.** Besides ASQ and ACQ, which
hold the admin queues' frames ("Bringing it up"), this step gives the
controller host addresses only in commands: the admin buffer again, as
PRP1 of the two Identify commands; the I/O completion queue's and
submission queue's frames, as PRP1 of the two Create commands, which the
controller keeps as the queues' bases until it is reset or the queues
deleted (5.3, 5.4); and the I/O buffer, as PRP1 of each Read. Set
Features, Number of Queues names no memory (no data pointer used). PRP2
and the Metadata Pointer are 0 in every command and name nothing: no
transfer crosses a page, and the format in use has no metadata as
NVM Express 1.4 reads it (MS 0 in the entry FLBAS bits 3:0 name), and
nothing that 1.4 reserves in FLBAS, that entry or DPS is set, nor more
than 16 formats listed, so, as far as the format in use is the one
1.4 defines, the namespace has no metadata; a later revision's wider
index, as recalled and not read here, would need one of those bits or
more formats ("The namespace"). All four
frames are ones the tracker handed the kernel and the driver keeps for
good, so the argument of the bring-up still holds: every address the
controller holds is one of the kernel's frames, none the firmware's,
and each means host memory (no controller memory buffer or persistent
memory region, refused before). No interrupt vector is given: the I/O
completion queue has IEN 0, and MSI and MSI-X stay off.

**When it fails.** A command that fails anywhere in the step (no
completion within CAP.TO, fatal status while waiting, an error status,
a completion for another command, from another queue or past the tail,
a refused doorbell or register, the clock) means the controller may
still hold work it was given, so, as after a failed bring-up, it is
reset again with `nvme::reset` and its bus mastering turned off, the
`LEFT` line says so (`reset again in <n>us, bus mastering turned off:
command=<value>` and the other forms of "When it fails" above), the
reset's own line follows, and every frame it was given stays its own
for good. The error lines are `BISMUTH KERNEL NVME NAMESPACE ERROR:
<ssss:bb:dd.f> ` (with `the active namespace list: ` or `Identify
Namespace: ` and the command's words, as for the Identify Controller
command; or a refusal: `its version, <value>, is below 1.1, which has no
active namespace list`, `it lists no active namespace`, `its first
active namespace, <n>, is past the <n> it says it has`, `namespace <n>
has no blocks`, `it lists <n> LBA formats, more than the 16 NVM Express
1.4 allows (Figure 245), so the format in use may not be the one FLBAS
bits 3:0 name`, `its FLBAS bits 7:5 read <value>, reserved in NVM Express
1.4 (Figure 245), so the format in use may not be the one bits 3:0
name`, `its LBA format in use has bits 31:26 at <value>, reserved in
NVM Express 1.4 (Figure 246)`, `its DPS bits 7:4 read <value>, reserved
in NVM Express 1.4 (Figure 245)`, `its format in use, <n>, is past the <n> it lists`, `its
format in use gives no block size from 512 bytes to 64 KiB`, `its blocks
are <n> bytes, not 512 or 4096, which the kernel reads`, `its blocks have
<n> bytes of metadata at the end of each, which a plain read would take
for data`, `... in a buffer of their own, which the kernel does not
give`, `protection information of type <n> is enabled, which the kernel
does not check`); `BISMUTH KERNEL NVME IO ERROR: <ssss:bb:dd.f> ` (`Set
Features, Number of Queues: `, `Create I/O Completion Queue: ` or `Create
I/O Submission Queue: ` and the command's words; the frames' words; `its
I/O queues' sizes were refused, <n> and <n> entries`); and `BISMUTH
KERNEL GPT ERROR: <ssss:bb:dd.f> ` (`reading from block <n>: ` and the
command's words; `the namespace cannot hold a table: <word>`; `its
largest transfer, <n> bytes, holds no whole block`; `the table asks for
<n> blocks from block <n>, past the namespace or more than the 16384
bytes the kernel reads`; `the reader refused the blocks it was given:
<word>`; `the reader asked for more than 9 runs of blocks`). A failure
that sends nothing more (a refusal of the disk's or of the reader's)
leaves it enabled with both pairs. Each is tested on the development
machine over a fake controller that serves blocks from an image (the
two tables `sfdisk` made for the GPT reader's tests, on 512- and
4096-byte blocks, and the boot test's) and completes late, never, with
errors, for another command, with short data (half a block: block 0
then reads blank) and wrong data (a byte of the primary's array turned
over: the backup is used); over the longest reading the reader asks for
(eight runs: the copy where the primary says damaged, the last block's
used, the primary's array damaged and the backup's read again) and runs
that are not whole pages (a 25-block array: three reads of eight blocks
and one of one); and it checks that no buffer is read while a command is
outstanding, on either pair. QEMU's machines give none of the error
lines.

**Checking the I/O frames.** In `nvme-stale-frames` the callback that
takes the I/O frames first fills the next three free frames with the
same nonzero pattern as for the admin queues and gives them back.
The tracker lends the lowest free frames first. No allocation intervenes.
Before the controller gets the addresses, the test checks all 1,024
aligned 32-bit words in each returned frame with volatile reads. It prints
`BISMUTH KERNEL NVME STALE IO filled=3 zero=3` after `IDENTIFY` and before
the driver reports the namespace. The counts are the frames filled and
the frames found entirely zero. The test kernel stops if either count
differs from three. This catches missing clearing even if the lender's
own read-back is removed too. It cannot show whether the lender read
back a frame that was cleared correctly.

**Limits of the first read.** Two paths in
`storage.rs` that QEMU never takes are noticed by no test, since that
file has none and no scenario reaches them: the condition before
`read_disk` (that the bring-up left the controller enabled and said who
it is), and printing the reset line after the read step has reset the
controller. The protective MBR of the boot test's image has an ending CHS
of 0xFFFFFF, though a disk of 2048 blocks could be given in CHS (the
verifier's reading of UEFI, from memory); the firmware accepts it, and the
kernel's reader does not look at the CHS fields.

**A directory and one file from a test disk.** Only the `nvme-test-file` test kernel,
which also enables `qemu-exit`, reads a file. The boot test supplies
private, read-only images made by `xtask/src/file_image.rs`. This is a
demonstration on controlled input. The partition ID is a selector, not
authentication. It does not let the normal kernel parse arbitrary file
systems, choose a native disk format or run anything it reads.

After printing the GPT, the driver requires both copies to be sound and
the namespace to use 512-byte blocks. It looks for exactly one partition
with unique ID `F0E1D2C3-B4A5-4697-8879-6A5B4C3D2E1F`, blocks 576 through
1535 inclusive, within the namespace. Two partitions share the data
type, so the type alone would not pick the right one. The safe reader in
`kernel/src/test_file.rs` asks for one sector at a time. It checks the
partition-relative address before every request. The adapter in
`kernel/src/storage.rs` sends one polled Read through the existing I/O
pair, checks no command remains outstanding, then copies the sector by
aligned volatile reads from the same data frame. The ordering assumption
is the one for the GPT reads. A read failure takes the same reset and
bus-master shutdown path. A refused file needs no reset.

The layout follows the FAT specification, version 1.03, sections
"Boot Sector and BPB", "FAT Data Structure" and "FAT Directory Structure".
The volume has 960 sectors, one reserved, two three-sector FATs, one
sector for 16 root entries and one sector per cluster. Before looking up
the file, the kernel lists supported entries in slot order from that same
root sector. It skips deleted slots and stops at the first zero entry
byte. It shows only archive entries (attribute 0x20) with an uppercase
short name made of letters, digits, hyphens and underscores. Each field
has its trailing spaces removed. The base name must be nonempty and a
dot is printed only for a nonempty extension. The byte size comes from
the directory entry. Listing a size does not cause a data read or verify
the listed file's allocation.

On `nvme-file` the kernel prints the listing before the file contents.

```text
BISMUTH KERNEL DIR HELLO.TXT bytes=19
BISMUTH KERNEL DIR EXTRA.BIN bytes=7
BISMUTH KERNEL DIR partition=1 files=2
```

The empty root gives just the count line with `files=0`. A damaged GPT
copy prevents listing. A later file-data read error leaves the listing
visible. Only the test kernel emits these lines.

For the automatic payload read, the reader looks
for the exact short name `HELLO   TXT`, stops at the end of the directory,
skips deleted entries and refuses a duplicate. It accepts only the
fixture's archive attribute and 1 to 1024 printable ASCII bytes without
a double quote. Up to 512 bytes require one data cluster. Longer files
require a distinct second data cluster inside the partition. The reader
checks that both FAT copies agree on every link and the final end marker
before reading either data sector. It checks the fields it relies on,
not every byte or every other file's allocation.

The reader quotes up to 64 bytes. For longer files it reuses one sector
buffer and computes FNV-1a over exactly the declared bytes in chain order.
The checksum demonstrates the contents without filling the early screen
buffer. It does not authenticate the file. On `nvme-file-chain` the
reader follows cluster 5 to 19 and completes 19 disk reads in all.

```text
BISMUTH KERNEL FILE partition=1 name=HELLO.TXT bytes=520 fnv1a=0xb2c5e95ad97d56f8
```

The payload line on `nvme-file` is
`BISMUTH KERNEL FILE partition=1 name=HELLO.TXT bytes=19 text="Hello from Bismuth!"`.
On `nvme-file-moved` it finds the entry in slot 3 instead of slot 0
and reads `Moved on disk!` from cluster 19 instead of 5. These two
boots add five reads to the eleven for the GPT: the boot sector, the
root, one sector of each FAT and the file data. With no entry on
`nvme-file-missing` it stops after the root and prints
`BISMUTH KERNEL FILE ERROR: HELLO.TXT not found`. All six driver frames
stay in use. No command writes the disk.

**Serial commands on the test disk.** The opt-in `nvme-test-console`
kernel enables `nvme-test-file` but waits for requests instead of printing
the directory and file automatically. After the GPT report, wait for
`BISMUTH KERNEL CONSOLE ready` on COM1 before sending each line.

- `ls` reads the volume header and root, then stops after the count.
- `cat NAME` checks the volume and root again and reads the exact name.
  For example, `cat EXTRA.BIN` prints `Example`. The same size, chain and
  printable text checks apply to every selected file. For 65 to 1024
  bytes, the checksum line is followed by one serial line of the form
  `BISMUTH KERNEL FILE DATA text="..."`. The console keeps up to 1024
  bytes on its stack and sends only the declared bytes after validating
  the entire file. It reads no sector twice for this output. A failed
  request cannot publish an earlier file or the first half of a file.
  Quotes and line breaks are excluded by the existing text check.
- `exit` resumes the rest of the boot. No command writes to the disk.

Use the displayed spelling with one to eight uppercase ASCII letters,
digits, underscores or hyphens, optionally followed by a dot and one to
three more such characters. Paths, extra spaces and wildcards are
rejected before disk access. The reader compares all eleven padded
bytes and refuses duplicate matches. A missing name returns to the
prompt after the root read. The stale entry after the end marker does
not make `STALE.TXT` available.

The reader uses the saved GPT and existing queue pair on each request.
A device read failure ends the session and follows the same reset and
bus-master shutdown path as the automatic read. The scripted boot
completes 33 reads, eleven for GPT, two for the listing, five each for
`EXTRA.BIN` and `HELLO.TXT`, two for the missing file and eight for
`LONG.TXT`, a 520-byte file in clusters 7 and 21.

The session polls COM1 with interrupts off. Prompts and replies go
only to the serial port, so repeated requests cannot exhaust the early
screen replay buffer. Ordinary boot diagnostics still reach the screen.
The session accepts up to eight lines of at most 32 printable bytes.
A carriage return, line feed or CRLF ends a line. Each line has a 30-second
deadline and a poll limit. The session reads at most 512 bytes including
line endings. Input is not echoed. This is a test interface
for the controlled disk only.

**Where the rules come from, for the first read.** Checked against the
NVM Express 1.4 text: the Identify command's single-page buffer, CNS
00h and 02h and the 1.0/1.1 note (5.15.1, Figure 244); the active list's
1,024 identifiers above NSID in increasing order (5.15.2.3) and the
zeros for an inactive namespace (5.15.2.1); NSZE, NCAP, NLBAF
(zero-based, at most 16), FLBAS (bits 3:0 the format, bit 4 metadata at
the end of the block, bits 7:5 reserved), MC, DPC and DPS (bits 2:0 the
protection type, bit 3 its place, bits 7:4 reserved) (Figure 245); LBADS
(a power of two, not below 9, 0 for not available), MS, RP and the
format's reserved bits 31:26 (Figure 246); the Metadata Pointer valid only for metadata not
interleaved, and PRP2 reserved for a transfer that crosses no page
(Figure 105); the PRP entry's offset and the PRP list (4.3); Number of
Queues, its zero-based counts in CDW11 and DW0, and its being issued
before any I/O queue is created (5.21.1.7); Set Features' FID in CDW10
(5.21); Create I/O Completion Queue's PRP1, QSIZE, QID, IV, IEN and PC,
and the identifier's bound by Number of Queues (5.3); Create I/O
Submission Queue's PRP1, QSIZE, QID, CQID, QPRIO and PC, PC 0 refused
with CAP.CQR set (5.4); the admin opcodes 01h, 05h, 06h and 09h (Figure
139) and Read's 02h (Figure 346); Read's SLBA, NLB zero-based, PRINFO,
FUA, LR and DSM (6.9); the initialisation's steps 7 to 10 (7.6.1); and
MDTS in units of CAP.MPSMIN (Figure 247). Read in the library's
documents, not in the UEFI specification itself here: the GPT's layout
and checks (UEFI 2.10, chapter 5, as `gpt/src/lib.rs` cites it section
by section). Written from memory and not checked: that a Controller
Reset leaves the Number of Queues feature to be set again (7.3.2 says
the I/O queues are deleted; that the feature's value goes back to its
default was not read); that the firmware's partition driver mends a
damaged primary from the backup (seen under QEMU, as above; its rule
not read); that QEMU names the drive given with `drive=` namespace 1;
and, as for the bring-up, the order of the device's writes, the
caches' coherence and the IOMMU.

**Where the rules come from.** PCI Local Bus Specification 3.0, chapter
6, "Configuration Space": "Configuration Space Organization" for the
command and status registers' place, "Device Control" for the command
register's bits (I/O space 0, memory space 1, bus master 2), "Device
Status" for the status bits cleared by writing ones, "Base Addresses"
for the address registers' layout and the sizing procedure (decoding off,
all ones, the bits that read back as zero), and appendix D, "Class
Codes", for base class 01; PCI Express Base Specification, ECAM, for the
4 KiB of each function; NVM Express Base Specification 1.4, "PCI
Header" (MLBAR, MUBAR) and "Register Definition" (CAP, VS, CC and CSTS at
0x00, 0x08, 0x14 and 0x1C, their fields as `bismuth-nvme` reads them).
For the reset, checked against the NVM Express 1.4 text: that clearing
EN from 1 is a Controller Reset, which deletes the I/O queues, resets the
admin queues, brings the controller to idle and leaves AQA, ASQ and ACQ
as they are, and that they may only be written while EN is 0 (3.1.5,
EN; 7.3.2); that clearing EN while RDY is 0 has undefined results
(3.1.5, EN); that AMS, MPS and CSS may only be changed while EN is 0,
and IOSQES and IOCQES not while I/O queues exist (3.1.5); SHN `00b`
meaning no notification and no effect (3.1.5, SHN); CAP.TO as the worst
case for RDY to change either way, in 500 ms (3.1.1); RDY cleared once
the controller is ready to be enabled again (3.1.6); CFS and the reset
that should clear it (3.1.6, 10.5); the shutdown procedure and its
advice against disabling the controller to shut it down (7.6.2); the
initialisation's wait for a previous reset and its writing of the admin
queue registers before enabling (7.6.1, steps 2 and 3); and that with
bus mastering off the controller may issue no memory or I/O request
(2.1.2, CMD, BME). Not found in the text and taken as read: that a
controller with EN 0 makes no access of its own beyond those the
reset's words name, which bus mastering off makes not matter; that an
interrupt message is a memory write, which bus mastering off therefore
stops (from the PCI specifications, from memory).
Checked against the NVM Express 1.4 text: that its registers may be read
with aligned 32-bit accesses, CAP as two halves (section 3, "Controller
Registers"), and that none of CAP, VS, CC and CSTS is cleared by reading;
not found stated there in so many words, that reading them has no other
effect. Written from memory and not checked section by section: the
subclass 08 and interface 02 for NVM Express (from the PCI Code and ID
Assignment Specification); that the sizing note asks for decoding off
rather than merely advising it; the 512 KiB of doorbells behind the 2 MiB
bound; and that the firmware's NVMe driver
may leave the controller enabled after boot services end (seen under
QEMU, not read anywhere).
For the bring-up, checked against the NVM Express 1.4 text: the
initialisation's order (7.6.1, steps 2 to 7); AMS, MPS and CSS set
before EN, and EN set from 0 only while RDY is 0 (3.1.5); RDY set once
commands may be submitted, and no command before it (3.1.6); AQA's
fields, zero-based, 2 to 4096 entries, and the admin queues physically
contiguous (3.1.8); ASQ and ACQ page-aligned 64-bit physical addresses,
the admin completion queue always on interrupt vector 0 (3.1.9, 3.1.10);
the doorbells' offsets and values, and that the host should not read
them (3.1.24, 3.1.25); the tail and head, their roll to zero, empty and
full, SQHD as consumption and not completion (4.1, 4.1.1 to 4.1.3); the
command identifier in CDW0 31:16 and PRPs for every admin command (4.2);
a PRP entry's page address and dword-aligned offset (4.3); the
completion entry's layout, the phase tag cleared by the host before EN,
written 1 on the first pass and inverted on each, and updated in the
last write of an entry written in several (4.6), and its status field
(4.6.1); the Identify command's single-page buffer and CNS 01h (5.15.1)
and the Identify Controller fields SN, MN, FR, MDTS (in units of
CAP.MPSMIN, as a power of two, 0 for no limit) and NN (Figure 247); ASCII
strings of 20h to 7Eh (1.5); and the command register's Interrupt
Disable and its having no effect on MSI or MSI-X (2.1.2). Written from
memory and not checked: the enable bits of the MSI and MSI-X message
control registers (PCI Local Bus Specification, the `bismuth-pci`
reader's own reading of them); x86's store ordering and the device's
coherence with the caches; that an Identify command's data is in memory
by the time its completion entry is (the posting order of a PCI Express
device's writes); and the IOMMU's effect on the addresses a device is
given.

## The screen

Once its leak test, its timer and its walk of the PCI buses are done, the
kernel prints on the screen too, through
the frame buffer the firmware set up: the memory whose bytes are the
pixels. The boot stage found it and the mode it is in (`docs/boot.md`,
"The display"), and the hand-off structure carries both
(`docs/handoff.md`, version 1.3). The decisions are in
`kernel/src/screen.rs`, which has no hardware code and is tested through
`xtask`; the console and the mapping are in `kernel/src/mirror.rs`; the
drawing is the `bismuth-display` library's.

**The mode.** The kernel reads the mode's 36 bytes with the library and,
before anything is mapped, checks it in three steps (`screen::check`).
First its own limits on the size: at most 16,384 pixels wide and 16,384
lines tall. Then the library's check against the frame buffer's size
(`ModeInformation::layout`): it draws only into a mode with a frame
buffer, a known pixel format, masks (in the bit-mask format) that are
non-empty, apart, each one run of bits and covering all 32 bits between
them, a non-zero size, lines at least as long as the width, and a frame
buffer at least as large as the mode needs. Last its own limit on the
bytes: at most 512 MiB of frame buffer (lines times bytes a line). So
the first refusal is the one reported: a 0 by 20000 mode is refused as
too tall, not as zero-sized, and a mode with no frame buffer that is
20000 pixels wide as too wide. A display of 8K at 32
bits a pixel needs about 127 MiB, one of 16K (15360 by 8640) about 506
MiB, so every real display fits; a mode past them is a wrong one, and
mapping it would take a table frame for every 2 MiB and clear every byte,
over whatever lies there: a boot stage made to report 65535 by 65535 with
a size to match kept the kernel busy with 16 GiB, printing nothing after
its leak test, for the three minutes it was watched; with the limits it
prints `the mode is wider than 16384 pixels: 65535` and ends normally.
A mode inside the limits is accepted whatever the device really has:
nothing compares the stated size with the device's memory, and nothing
the kernel holds could. The hand-off gives the frame buffer's address,
the size the firmware states and the mode; the device's own memory is
the size of the display adapter's address register, which only writing
all ones to that register and reading it back tells, and the walk of
the PCI buses writes nothing (sizing belongs with a display driver,
which would also have to find which function's register holds the frame
buffer). What can be known is checked: the mode's bytes against the
stated size (the library), against the kernel's limits, and, when it
is mapped, against memory the map covers and every device mapped before
it ("Device memory", "What has been mapped"), which by then are the
interrupt controllers, the HPET and every PCI bus walked; and only the
bytes the mode needs are mapped. What cannot is a stated size past the
device's end running into a device the kernel has not mapped, such as
another function's address register, which the walk prints but does
not map. With the
largest accepted mode, 16384 by 8192 (512 MiB), stated over QEMU's 16 MiB
display device, the kernel took about 43 s to map and clear it, printing
nothing meanwhile, and the clear wrote past the device's memory, into a
range where QEMU's firmware places other functions' registers (the SATA
controller's `bar5=m32:0x81010000` in "The PCI buses"), which the kernel
does not map, so the record of device mappings would not refuse it
either. A real
large mode, 2560 by 1600, took about 0.8 s.
QEMU's mode is 1280 by 800, blue-green-red, 1280 pixels a line, a frame
buffer of exactly 4,096,000 bytes at `0x80000000`:
what the library expected, its verifier's blue-green-red included, and
what QEMU says of its device (`docs/boot.md`, "The display").

**The mapping.** The frame buffer is device memory, not in the map of
physical memory, so it gets a mapping of its own with `device::map`,
exactly the bytes the mode needs (QEMU's device has 16 MiB; the mode uses
4,096,000 of them, 1000 pages), uncached like every device mapping.
Write-combining, which suits a frame buffer far better, needs the page
attribute table reprogrammed and is a later task. Before mapping, the
kernel checks the page attribute table's entry 3 again; after, it looks
up the first page of every 2 MiB the mapping reaches and its last page,
which covers each of its last-level tables, and each must lead to its own
physical page, readable, writable, not executable, uncached. The table
frames the mapping takes must be what its place in the device area calls
for (`screen::table_frames`): one last-level table, directory and
directory-pointer table for each 2 MiB, 1 GiB and 512 GiB the range
touches that no earlier mapping touched, since the area is handed out
upward and every address below the mapping's start was mapped before.
Under QEMU the screen goes at `0xffff808000103000`, after the local and
I/O interrupt controllers' pages, the HPET's and bus 0's MiB, and takes
two frames: the 1000 pages run from the area's first 2 MiB, whose
last-level table the earlier mappings made, through the second into
the third, whose tables are new. Where it goes follows from what was
mapped before it: without an HPET a page sooner, at
`0xffff808000102000`, two frames again; behind the `pci-bridge`
scenario's three buses at `0xffff808000303000`, in the second table
the walk made and two more; after the `pci-devices` scenario's NVMe
controller's 16 KiB at `0xffff808000107000`, two frames ("Reaching a
device"). Before the timer and the walk came first it
went at `0xffff808000001000` and took one frame.

**Lending it.** The library draws into a `&mut [u8]`. `device::lend_bytes`
makes one from a mapping, once: it takes the mapping's `Registers`, its
only handle, and gives back a `'static` slice of exactly the bytes asked
for. Its contract is that the device memory behaves as memory (every
byte may be read and written in any size and order, a read has no side
effect and gives back what was last written, as a frame buffer does) and
that nothing else uses that physical memory. The firmware's boot services
have ended. The map of physical memory does not map it: `device::map`
refuses a range that overlaps memory the map covers or shares a 2 MiB
block the map maps, though not one merely below the reach (with 5 GiB the
frame buffer at 2 GiB lies inside the reach, in a block the map leaves
out, and is accepted). Nor does any other device mapping: the device
area records every physical page it maps, so a frame buffer over a page
of a device mapped before it (the interrupt controllers, the HPET, the
PCI buses walked) is refused with `the range overlaps a device mapped
before at <address>`, and any mapping after it that would cover one of
its pages is refused the same way (QEMU's frame buffer is at
`0x80000000`; the local controller at `0xfee00000`, the I/O controller
at `0xfec00000`, the HPET at `0xfed00000` and the configuration space
at `0xe0000000`). So the contract left to the caller is only that the
memory behaves as memory and that nothing outside the kernel uses it.
Device mappings are never unmapped, so `'static` holds. The writes are
ordinary, not volatile: the compiler may drop a write a later one
replaces, which changes only how the screen gets to the same picture.

**The console.** One console, `display::Console`, on a surface over those
bytes, at the largest whole scale that still leaves 100 columns and 30
rows of the font's 8 by 16 cells, and at least 1: scale 1 at 1280 by 800
(160 by 50 cells), 2 at 1920 by 1080 (120 by 33), 4 at 3840 by 2160. The
text is a light grey, `#E0E0E0`, on a very dark blue-grey, `#101820`: grey
rather than white so the one-pixel strokes do not glare, and a ground
near black so the screen is calm when it holds little. How it looks is
the owner's call; the boot test keeps a picture (`docs/testing.md`, "The
screen").

**The grid.** The console keeps what each cell shows in a grid in
ordinary memory, one byte a cell (the character's ASCII code, and DEL for
every character drawn as the replacement shape), and draws from the grid
and the font only: nothing the kernel runs reads the frame buffer. A
scroll moves the grid's rows up one, blanks the bottom one, and draws only
the cells whose character changed. A cell that shows the same character
after the scroll as before, such as the `BISMUTH KERNEL ` most lines start
with or the blank cells after a short line, is not drawn again, and
neither is a character written into a cell that already shows it. That is
the whole of the choice: a cell is drawn whole or not at all, and only its
one byte is compared, which is simple to get right and is held, over 400
random texts and chosen ones, to the picture the old scroll gave
(`display/src/tests.rs`). The console knows what a cell shows only once it
has drawn or cleared it; the kernel clears the screen before its first
line, so in the kernel every cell is known. On a console never cleared, a
scroll draws a cell it never drew as the background, where the old scroll
moved whatever pixels were there.

The kernel has no heap, so the grid is a static, `mirror::GRID`, of
`screen::GRID_CELLS` bytes, 32 KiB, all zero until used, so it takes
memory but no room in the kernel file. It is a `lend::LendOnce`
("Records that live for the whole run"): its flag is taken with an
atomic swap, never waited for and never given back, so the cells are
lent once, for good, to the console, as `device::lend_bytes` lends the
frame buffer, and the console then lives in the mirror's state and is
used only under the mirror's flag. `mirror.rs` has no `unsafe` of its
own for the grid. The grid is not in the mirror's static
itself because the console holds it as a borrowed slice, and a static
cannot lend part of itself to a value it also holds; it is not on the
stack, where 32 KiB would not fit beside the kernel's own frames (the
timer's bound is 16 KiB). A fault report still reaches the screen when
the mirror's flag is free and is never kept waiting: the grid is reached
only through the console, under that flag, which a writer takes or gives
up on at once.

The bound: 32,768 cells hold every mode up to 3840 by 2160 at the scale
the kernel picks. The most within that is 28,320 (3840 by 944 to 959,
which a height under 960 keeps at scale 1: 480 by 59); QEMU's 1280 by 800
takes 8,000, 1920 by 1080 and 3840 by 2160 3,960 each. A mode with more
cells, which the kernel's limits allow (1599 by 16384 is 199 by 1024
cells at scale 1), is drawn on as many whole rows from the top as the
grid holds, with every column, and the rest of the screen stays as the
clear left it; fewer columns only when one row has more cells than the
grid, which no accepted mode has (the widest is 2,048). The kernel then
prints `BISMUTH KERNEL SCREEN GRID cells=<columns>x<rows> of
<columns>x<rows> held=32768` after its `SCREEN` line, the cells drawn on
and the screen's: a line of its own, since the `SCREEN` line has no room
left under 160 characters. QEMU's standard display gives no such mode;
the line and the cut are tested on the development machine
(`kernel/src/screen.rs`).

**Nothing reads.** The display library's methods that read pixels back,
`Surface::pixel`, `Surface::scroll_up`, `Surface::into_bytes`,
`Console::surface` and `Console::into_surface`, and its
`ReadingConsole`, the console as it was before it kept a grid, which
scrolls by moving pixels, exist only in its own tests and with its
`read-back` feature, which `xtask` turns on to render the expected
picture with the reading console and the kernel does not: built for the kernel, the
library has no call that reads the frame buffer, so kernel code that
tried would not compile. The kernel still holds the frame buffer as the
`&mut [u8]` `device::lend_bytes` gives, which it only hands to
`Surface::new`. A type that can only be written, lent in its place, would
close that too, but every write the library makes goes through byte
slices, so it would change the library throughout, and the device
mapping's code belongs to other work; it is not done here.

**How a line reaches the screen.** Every line the kernel prints goes
through the serial writer, `serial::Com1::write_str`, the fault report and
the panic handler's included, and most are printed in a dozen pieces or
so: the text, a number, more text. The writer sends each piece to the
serial port, then hands the same piece to `mirror::text`, the one place
text reaches the screen. The mirror collects the pieces in a buffer of
512 bytes (`screen::Line`). For a line that fits, it draws nothing until the newline has
come, and so has been sent to the port: a line is all on the serial port
before any of it is drawn. Drawing each piece as it came, as this
branch first did, let a fault in the console code, or a non-maskable
interrupt that arrived while it drew, end the kernel in the middle of a
line, whose rest never reached the port. In the ordinary 5 GiB QEMU
boot, the longest line measured was the 152-byte `SCREEN` line. Its
line type holds up to 256 bytes, and 512 leaves room for its numbers
at their widest. The `screen-scroll` test prints a 545-character line.
Such a line is drawn in parts as the buffer fills, whole characters
only. A fault while one part is drawn could still cut the line on the
port. The last buffered part waits for the newline before it is drawn.
Every line the kernel prints today ends in one. When the boot test
expects `BISMUTH KERNEL OK`, it checks that the matched line ends in a
newline. It does not require one on every error or fault line.

The line and the console live in one static behind a flag that is
*taken*, never waited for: a writer takes it with an atomic swap, and if
it was already taken, by a writer the current one interrupted, the text
is neither collected nor drawn. So the console is never entered twice and
nothing can wait on it for ever. A fault inside the console code leaves
the flag taken for good: the screen stays as it was, and every later
line, the fault's report among them, goes to the serial port only.

The host test in `kernel/src/mirror.rs`, compiled through `xtask`, follows
the actual static through Early, Shown and Off in one sequence. It checks
split-line collection, release after normal calls, refusal with the flag
already held and no borrow alive, successful later text, and no collection
after Off. Actual `show` clears owned host pixels, replays a truncated early
buffer with exact retained/lost counts and its trailing newline, and keeps
an incomplete line until later text completes it. A second `show` clears a
fresh console, returns zero replay counts and receives subsequent lines.
Pixel snapshots use the display library's host read-back API under the
ordinary flag, with no unsafe fixture or static reset. The test does not
deliver interrupts or faults or test multicore ordering, serial-before-screen
integration, hardware screen setup, mapping or grid lending.

**A fault report.** Interrupt handlers do print: every vector's stub
calls `vectors::report`, so the non-maskable interrupt and the machine
check, which can arrive at any moment even with interrupts off, print a
report as a fault does, and so does the panic handler. The handler sets
the serial port up again and writes the report through the same writer,
ending with its newline, then stops. So the report's last piece, and with
it all of the report, is on the port before the mirror draws any of it,
and a fault while it is drawn starts a report of its own after a whole
one. A fault inside the console code, or a non-maskable interrupt or
machine check that arrives while it draws, finds the flag taken: its
report is neither collected nor drawn, goes to the port whole, and the
line that was being drawn is whole there already. One that arrives while
a line is being sent, not drawn, ends that line where it was, on the port
as on the screen: that is the serial writer's own limit, not the
screen's; its report then follows the start of that line in the buffer
and is drawn with it. There is one short window in which the two differ:
after the line's last piece, with its newline, is on the port but before
the mirror has collected it. Then the port shows the whole line and the
report on a row of its own, while the screen shows the line without its
last piece and the report joined to the same row. Under QEMU, with lines of 175 characters that wrap
and scroll in the middle of a piece, the monitor's `nmi` command sent
while the console drew gave a whole report after a whole line three
times out of three, where drawing each piece had cut the line before the
report once in three.

**What was printed before.** The kernel's lines up to the screen's (the
controllers', the timer's, a line per PCI function and the NVMe line
come before it, so the boot test's added devices make more; each boot's
count is its `SCREEN` line's `replayed=`) are kept as they are printed
in a buffer of
4 KiB in the same static (`screen::Early`) and drawn first when the
console is ready, after it clears the screen. The buffer was 2 KiB while
the screen came straight after the leak test, at about 750 bytes; with
the timer and the walk first, 2 KiB would have left a normal boot 78
bytes to spare and cut the `pci-bridge` boot's by 300, so it is 4 KiB,
about twice a normal boot's. That is cheap (4 KiB of writable data,
one copy of each byte) and worth it: someone looking at a machine without
a serial cable sees the whole of the kernel's start. What does not fit is
not kept, whole characters only, and counted; when the buffer was cut in
the middle of a line, the replay ends with a newline, so the `SCREEN` line
starts a row of its own. The boot stage's lines,
which go to the serial port before the kernel runs, and the firmware's
console text, which the clearing wipes, are not on the screen. Without a
screen the buffer stops filling.

**The line.** `BISMUTH KERNEL SCREEN width=<n> height=<n> format=<rgb,
bgr or mask> scale=<n> cells=<columns>x<rows> fb=<address> at=<address>
frames=<n> in-use=<n> replayed=<bytes> lost=<bytes>`, the first line drawn
as it is printed, under QEMU:

`BISMUTH KERNEL SCREEN width=1280 height=800 format=bgr scale=1 cells=160x50 fb=0x80000000 at=0xffff808000103000 frames=2 in-use=11 replayed=... lost=0`

the resolution and format as the library read them, the scale and cells,
the frame buffer's physical address and where it is mapped, the table
frames the mapping took and the frames in use after it (the PCI walk's
in-use plus those), and the bytes drawn from the buffer and lost. It is
kept under 160 characters, one line of cells at scale 1 (the pixels a
line takes are on the boot stage's line). When the grid covers fewer
cells than the screen has, the `GRID` line above follows it. Without a
display it prints
`BISMUTH KERNEL SCREEN none: the hand-off gives no display`. Every way of
not using the screen is a line, `BISMUTH KERNEL SCREEN ERROR: ` and the
reason, and the kernel carries on with the serial port only: a mode the
library refuses (`the mode has no frame buffer`, `the pixel format is
unknown: <n>`, `the mode has no pixels`, `a line is shorter than the
width`, `a colour's mask is empty`, `the masks overlap`, `a mask is not
one run of bits`, `the masks do not cover 32 bits`, `the frame buffer's
size overflows`, `the frame buffer is smaller than the mode needs`, `the
screen is smaller than one cell`, `the console's grid holds no cell`); a
grid lent before, which only a second start could meet (`the console's
grid is lent already`); a mode past the kernel's limits (`the
mode is wider than 16384 pixels: <n>`, `the mode is taller than 16384
lines: <n>`, `the mode needs more than 512 MiB of frame buffer, bytes:
<n>`); a mapping `device::map` refuses or that
fails, in the words of its `DEVICE ERROR` line (`the range overlaps memory
the map covers at <address>`, `the range shares a 2 MiB block the map maps
at <address>`, `the range overlaps a device mapped before at <address>`,
`the record of device mappings is full, ranges: <n>`, `the range does
not fit what is left of the device area,
pages: <n>`, `no free frame for a table`, `a table may not be written at
<address>`, `the page is not mapped as it should be at <address>`, `the
page attribute table does not make entry 3 uncached: <value>`, and the
rest); and `the mapping took another number of table frames than
expected: <n>`. The mode refusals, the limits and the range refusals for
a frame buffer are tested on the development machine
(`kernel/src/screen.rs`). One refusal is booted: QEMU's `ramfb` device
(`-vga none -device ramfb`) gives a frame buffer of 800 by 600 that the
firmware allocates in the machine's memory, in a 2 MiB block it shares
with memory the map covers, and the `ramfb` scenario expects `the range
shares a 2 MiB block the map maps at <address>` and then `BISMUTH KERNEL
OK`, on the serial port only. QEMU's standard display gives no mode the
library refuses or past the limits, and no frame is missing there.

**What a fault does.** A fault after the screen is in use prints its
`FAULT` line on the serial port and then, once the line is whole, on the
screen, from the fault's handler, on whatever stack it runs on (the
double fault's, the non-maskable interrupt's and the machine check's own
16 KiB stacks among them). A whole report, drawn with a scroll, took
3,343 bytes of the double fault's stack and 3,344 of the non-maskable
interrupt's, and 1,064 without a display (figures below). The
`screen-fault` scenario captures one (`docs/testing.md`, "The screen").

**What it costs.** Measured on the development machine under QEMU without
acceleration, with the debug kernel the boot test runs:

- Starting the screen (the mapping, its checks, clearing 1280 by 800
  pixels and drawing the 745 bytes kept then, before the timer and the
  walk came first; not measured again since) took about 0.4 s, about 1.7
  billion time-stamp ticks; a 256 MiB boot that reaches the kernel's end
  took 3.2 s with a display against 2.6 s with `-vga none` in the same
  run of the boot test, the firmware's own display work included.
- A scroll used to move every cell row but the top one up, one line of
  pixels at a time, and clear one row: at 1280 by 800 with scale 1,
  4,014,080 bytes read from the frame buffer and as many written, and
  81,920 bytes cleared. It now reads nothing from the frame buffer and
  writes only the cells whose character changed ("The grid"). Measured in
  copies of the kernel before and after the change (not committed), each
  printing 50 short lines to fill the screen and then timing, with the
  time-stamp counter, the forty lines of `screen::scroll_line` used
  then. Every fifth line was 200 characters long. The forty lines took
  48 rows and so 48 scrolls, each with the drawing of its new line;
  three boots each, alternating, with the debug kernel the boot test
  runs: 58.6 to 60.3 billion ticks before (1.22 to 1.26 billion a row,
  about 0.28 s at the development machine's 4.4 GHz, if QEMU's counter
  runs at the host's rate), 28.7 to 33.1 billion after (0.60 to 0.69
  billion a row, about 0.15 s): about twice as fast. After the change a
  row drew 2,828 cells on average (135,734 in all), about a third of the
  8,000, since the scroll lines change most of their letters from one to
  the next; the serial port's share, timed with `-vga none`, is about
  50 million ticks for all 48. Almost all of the rest is the debug
  build's code under QEMU's emulation: with the `display` library built
  optimised (`opt-level = 2` for that package, tried in the copies only),
  one boot each took 0.80 billion ticks before and 0.43 billion after,
  about 3.8 and 2.0 ms a row. QEMU's frame buffer is ordinary host
  memory, where a read costs what a write does, so these figures say
  little about real hardware, where the mapping is uncached and every
  read waits for the device: there the old scroll's four million reads
  were the slow part, and they are gone. Nothing was measured on real
  hardware.
- The glyph drawing writes each line of a glyph through one slice now,
  not one pixel at a time: with a pixel at a time, the first version of
  the grid made the `screen-scroll` scenario take 53 s; with a slice a
  line it took 10.8 s, against 3.0 s for `screen`, in the same run of the
  boot test.
- The stack: starting the screen went to 19,048 bytes below the kernel
  stack's top (the lookups copy whole tables onto the stack, as for the
  local interrupt controller), against 5,304 for the path without a
  display (`-vga none`). Measured in a copy of the kernel with
  `cpu::mark_stack` just before `mirror::start` and `cpu::stack_used`
  just after, the way the `PHYSICAL MAP` line measures the proof; the
  figures are the same before and after the line buffer, and depend a
  little on where the two calls go (a review with its own
  instrumentation saw 22,280, and the first version of this section
  gave 19,096); all three figures are from when the screen's step was
  added (historical figures). The proof's figure on the `PHYSICAL MAP`
  line did not change with the screen.
- The fault stacks: a whole `FAULT` report, drawn on a screen already
  full so that it scrolled, went to 3,343 bytes below the top of the
  double fault's stack (`fault-stack-overflow`) and 3,344 below the top
  of the non-maskable interrupt's (QEMU's `nmi` while the kernel halted
  after its last line), and 1,064 for both with `-vga none`, where
  nothing is drawn, leaving 13,040 of the 16 KiB. Measured in a copy of
  the kernel whose handler, after the report, finds the lowest byte of
  each stack that is no longer zero (the stacks are zeroed statics, used
  by nothing before); 60 lines of 175 characters printed just before the
  deliberate fault filled the screen. A review measured the same four
  figures the same way before the first NVMe step was merged in, and
  3,104 before the console kept a grid (3,120 was given here then): the
  grid's drawing costs about 240 bytes more. An `nmi` sent before the
  kernel had finished drawing its last line took only 1,064 with a
  display: the console's flag was held, so the handler drew nothing. The
  version that drew each piece as it came took 2,640 and 1,080 measured
  the same way: collecting the line costs about 480 bytes more when it is
  drawn.
- Memory: 4 KiB for the early buffer, 512 bytes for the line being
  collected and about 100 bytes for the console, in the kernel's writable
  data, and 32 KiB for the grid in its zeroed data; two table frames from
  the tracker under QEMU.

## The fault scenarios

The boot test builds one more kernel file per deliberate fault, each with
one of the kernel's `fault-*` features (`kernel/src/deliberate.rs`). Each
boots like the normal kernel up to `BISMUTH KERNEL TABLES OK` and then,
on its own descriptor tables, reads the hand-off structure and prints its
`MEMORY` line (`docs/boot.md`), proves the map of physical memory, reads
the ACPI tables, sets up its free memory, switches to its own address
table, maps the local interrupt controller, runs its leak test, sets up
the interrupt controllers and lets its timer tick, walks the PCI buses
and puts the screen in use, printing each line, then makes its fault, on
its own address table, with interrupts off again but for
`fault-interrupts-on`, and must print the kernel's own `FAULT` line, never `BISMUTH KERNEL OK`, and
exit with 67. The line's vector, name and error code must be
exact; RIP, RSP and CR2 must match the addresses or ranges given below.
Segment ranges come from the kernel file. For `fault-run-map`, both RIP
and CR2 must equal `0xFFFF_8000_0000_0000 + frame * 4096`, using the bounded
frame number from the `PHYSICAL MAP` line printed before the fault. For
`fault-read-hole`, CR2 must equal `0xffff800080000000`, the map address of
physical 2 GiB in the test's 5 GiB machine. "Code", "read-only" and "writable" are the kernel's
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
| `fault-unowned-vector` | raises vector 254, the last nobody owns, with `int 254` | `vector=254 interrupt error=0x0` | code | stack | - |
| `fault-run-map` | writes `ret` to the free page through the map and calls it there | `vector=14 #PF error=0x11` | the proof frame's map address | stack | the proof frame's map address |
| `fault-read-hole` | reads the first 2 MiB block inside the reach that no covered region of the hand-off touches (with 5 GiB, the one at 2 GiB) | `vector=14 #PF error=0x0` | code | stack | `0xffff800080000000` |
| `fault-read-lower` | reads the free page's physical address as a lower-half address, which the firmware mapped to itself | `vector=14 #PF error=0x0` | code | stack | lower |
| `fault-run-device` | calls the local interrupt controller's mapping | `vector=14 #PF error=0x11` | the device page | stack | the device page |
| `fault-interrupts-on` | leaves the timer running and interrupts on, waits for a tick, runs `ud2` | `vector=6 #UD error=0x0` | code | stack | - |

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
undefined, so it is not checked). `fault-unowned-vector` shows a vector
nobody owns still leads to the report; that the table covers all 256
vectors is shown by every boot's own `int 255`, which with one entry
fewer would raise a general-protection fault instead.
`fault-interrupts-on` shows a fault taken with interrupts on and the
timer ticking is reported the same. `fault-run-map` and `fault-read-hole` show the processor holds
the map of physical memory to what the boot stage built: its pages do not
run (0x11, at an address in the map), and a block it leaves out is really
missing (0x0, a read). And every one of them is taken on the kernel's
own address table, so the interrupt table, the task state segment, the
emergency stacks and the stubs are all reached through it: had any of
them been in the lower half, the first fault after the switch would not
have been delivered. `fault-read-lower` and `fault-run-device` show the switch removed the firmware's
mappings (the page the read hits was the firmware's, mapped to itself,
until the switch; QEMU's run printed `cr2=0xfe45000`) and that a device
mapping does not run (0x11 at `0xffff808000000000`, no read of the
controller made).

**What they do not prove.** Only these vectors are raised; the other
stubs are checked only through the shared mask and the table's test. The
non-maskable interrupt and machine check stacks are set up but never used.
Only the timer's and the spurious interrupt's handlers return; a fault
inside the timer's handler is not made by any scenario. The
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
