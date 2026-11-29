//! Processor instructions the kernel uses. The kernel's `unsafe` lives
//! here, in `port`, `serial` and `handoff`, in `load`, `takeover`,
//! `vectors` and `deliberate`, which take the processor's tables over from
//! the firmware, in `physical`, which reads and writes through the map of
//! physical memory and lends the kernel's own address tables, in `device`,
//! which reads and writes a device's registers and lends the frame
//! buffer's bytes, in `controllers`, which drives the interrupt controllers
//! and clocks through `device` and `port`, in `mirror`, which keeps the
//! screen's console in a static, and in `main`'s calls to them for the
//! proof of the map and the switch to the kernel's own tables.

use core::arch::{asm, naked_asm};

/// Entry point. The linker's default entry symbol for this target is
/// `_start`, so the ELF file's entry address points here.
///
/// A naked stub, not a Rust function, because its job is to record the
/// stack pointer and flags exactly as the boot stage left them, and
/// compiled code may change the stack pointer before its first line runs.
/// It then puts the processor in the state the System V AMD64 psABI,
/// section 3.2 "Function Calling Sequence", promises a function on entry,
/// whatever it was given, and calls [`crate::kernel_main`] with the
/// hand-off structure's address and what it recorded, which checks them
/// against the entry contract. The boot stage leaves the address in `rdi`,
/// the first argument's register, which the stub does not touch:
///
/// 1. `mov rsi, rsp`: the stack pointer, the second argument.
/// 2. `pushfq`, `pop rdx`: `RFLAGS`, the third argument. This uses the
///    eight bytes below the stack pointer and leaves it as it was.
/// 3. `cld`: the compiler relies on the direction flag being clear.
/// 4. `and rsp, -16`, `call`: the call pushes its return address on a
///    16-byte boundary, so the stack pointer is 8 below one at
///    `kernel_main`'s entry, as the calling convention requires. With the
///    stack the contract gives, it moves down 16 bytes.
/// 5. `ud2`: `kernel_main` never returns; were it to, this faults.
///
/// The instructions are in the SDM, each under its own entry: `AND`,
/// `CALL` and `CLD` in volume 2A, `MOV`, `POP`, `PUSHFQ` and `UD2` in
/// volume 2B. `PUSHFQ` in ring 0 pushes `RFLAGS` as it is, interrupt and
/// direction flags included.
#[unsafe(naked)]
#[unsafe(no_mangle)]
pub extern "sysv64" fn _start() -> ! {
    // SAFETY: entered by the boot stage's jump, with the stack the entry
    // contract gives (`docs/boot.md`): at least 16 writable bytes below
    // the stack pointer, which steps 2 and 4 use. Nothing else is read or
    // written, and `kernel_main` is an `extern "sysv64"` function taking
    // three `u64`s, in `rdi`, `rsi` and `rdx`, that never returns.
    naked_asm!(
        "mov rsi, rsp",
        "pushfq",
        "pop rdx",
        "cld",
        "and rsp, -16",
        "call {main}",
        "ud2",
        main = sym crate::kernel_main,
    )
}

/// `CR0.WP`, bit 16: read-only pages refuse writes from ring 0 too (SDM
/// vol. 3A, chapter "System Architecture Overview", section "Control
/// Registers").
pub const CR0_WP: u64 = 1 << 16;

// `MOV` to and from a control register leaves OF, SF, ZF, AF, PF and CF
// undefined (SDM vol. 2B, "MOV—Move to/from Control Registers"), so these
// blocks do not promise to keep the flags.

/// Reads CR0.
pub fn cr0() -> u64 {
    let value;
    // SAFETY: reading CR0 is allowed in ring 0 and changes nothing.
    unsafe { asm!("mov {}, cr0", out(reg) value, options(nomem, nostack)) }
    value
}

/// Writes CR0.
///
/// # Safety
///
/// `value` must be CR0 as it is with only bits the caller understands
/// changed: the others keep paging, protection and caching as they are.
pub unsafe fn write_cr0(value: u64) {
    // SAFETY: the caller vouches for the value. Not `nomem`: a change to
    // `WP` changes which memory writes succeed.
    unsafe { asm!("mov cr0, {}", in(reg) value, options(nostack)) }
}

/// Reads CR2: the address a page fault was raised for, until the next one
/// (SDM vol. 3A, "Control Registers").
pub fn cr2() -> u64 {
    let value;
    // SAFETY: reading CR2 is allowed in ring 0 and changes nothing.
    unsafe { asm!("mov {}, cr2", out(reg) value, options(nomem, nostack)) }
    value
}

/// Reads CR3: the physical address of the top-level address table in bits
/// 51:12, with caching bits below (SDM vol. 3A, "Control Registers", and
/// ch. 4, "4-Level Paging and 5-Level Paging", the table "Use of CR3 with
/// 4-Level Paging").
pub fn cr3() -> u64 {
    let value;
    // SAFETY: reading CR3 is allowed in ring 0 and changes nothing.
    unsafe { asm!("mov {}, cr3", out(reg) value, options(nomem, nostack)) }
    value
}

/// The bits of CR3 that hold the top-level table's physical address: 51:12.
pub const CR3_ADDRESS: u64 = 0x000F_FFFF_FFFF_F000;

/// `CR4.PGE`, bit 7: global pages are enabled (SDM vol. 3A, "Control
/// Registers").
const CR4_PGE: u64 = 1 << 7;

/// Makes the top-level table at physical address `root` the one the
/// processor uses, then empties every translation it has cached, global
/// ones among them.
///
/// The write to CR3 is SDM vol. 3A ch. 4, "Operations that Invalidate TLBs
/// and Paging-Structure Caches": it empties the cached translations of the
/// current PCID except global ones. The boot stage writes no global page
/// (the `paging` library never sets bit 8), but the firmware's own entries
/// in the lower half may, if it turned `CR4.PGE` on; the same section says
/// a write to CR4 that changes `PGE` empties every cached translation,
/// global ones and every PCID's included. So `PGE` is flipped and put back:
/// two such writes, whatever it was. CR3 is written with the address alone:
/// write-through and cache-disable clear, so the top-level table is read
/// write-back, and PCID 0 should `CR4.PCIDE` be on.
///
/// # Safety
///
/// `root` must be a 4 KiB-aligned top-level table below 2^52 that maps the
/// code running, its stack, the descriptor tables, the task state segment
/// and the emergency stacks at the addresses they have now, and every
/// address the kernel uses from here on.
pub unsafe fn switch_tables(root: u64) {
    // SAFETY: by the contract the new table maps everything the next
    // instructions use, so the switch changes no address they touch. The
    // CR4 writes change only `PGE`, which decides only whether global
    // translations may be kept, and put it back as it was. Not `nomem`: the
    // tables in use change. Interrupts are off, so no maskable interrupt
    // runs between the writes; a non-maskable interrupt, a machine check or
    // a system-management interrupt still can. One that comes after the
    // CR3 write runs on the new table, which is fine: by the contract it
    // maps the descriptor tables, the task state segment and the emergency
    // stacks the first two's handlers use, at the addresses they had. The
    // system-management handler runs in its own environment and puts CR3
    // and CR4 back as they were when it returns.
    unsafe {
        asm!(
            "mov cr3, {root}",
            "mov {cr4}, cr4",
            "xor {cr4}, {pge}",
            "mov cr4, {cr4}",
            "xor {cr4}, {pge}",
            "mov cr4, {cr4}",
            root = in(reg) root & CR3_ADDRESS,
            cr4 = out(reg) _,
            pge = in(reg) CR4_PGE,
            options(nostack),
        );
    }
}

/// The bases of the segment table and the interrupt table as the processor
/// holds them, read with `sgdt` and `sidt` (SDM vol. 2B, "SGDT—Store Global
/// Descriptor Table Register" and "SIDT—Store Interrupt Descriptor Table
/// Register": in 64-bit mode two bytes of limit, then eight of base).
pub fn descriptor_bases() -> (u64, u64) {
    let mut gdt = [0u8; 10];
    let mut idt = [0u8; 10];
    // SAFETY: each instruction writes exactly ten bytes at the address it
    // is given, the two arrays here, and changes nothing else; both are
    // allowed in ring 0.
    unsafe {
        asm!(
            "sgdt [{gdt}]",
            "sidt [{idt}]",
            gdt = in(reg) gdt.as_mut_ptr(),
            idt = in(reg) idt.as_mut_ptr(),
            options(nostack, preserves_flags),
        );
    }
    let base = |bytes: [u8; 10]| {
        let [_, _, b0, b1, b2, b3, b4, b5, b6, b7] = bytes;
        u64::from_le_bytes([b0, b1, b2, b3, b4, b5, b6, b7])
    };
    (base(gdt), base(idt))
}

/// Reads `IA32_PAT`, MSR 277h, the page attribute table (SDM vol. 3A,
/// chapter "Memory Cache Control", "IA32_PAT MSR"; the MSR's number is in
/// vol. 4, "Model-Specific Registers"). `RDMSR` (SDM vol. 2B) puts the high
/// half in `edx` and the low half in `eax`.
pub fn pat() -> u64 {
    let (low, high): (u32, u32);
    // SAFETY: reading `IA32_PAT` is allowed in ring 0 on every processor
    // with the page attribute table, which every 64-bit one has (were it
    // missing, the read raises #GP, which the kernel reports); it changes
    // nothing.
    unsafe {
        asm!("rdmsr", in("ecx") 0x277u32, out("eax") low, out("edx") high,
            options(nomem, nostack, preserves_flags));
    }
    u64::from(high) << 32 | u64::from(low)
}

/// Reads `IA32_APIC_BASE`, MSR 1Bh (SDM vol. 3A, "Local APIC Status and
/// Location"; the number is in vol. 4), with `RDMSR` as for [`pat`].
pub fn apic_base() -> u64 {
    let (low, high): (u32, u32);
    // SAFETY: the MSR exists on every processor with a local interrupt
    // controller, which the caller has found `CPUID` reporting
    // ([`has_local_apic`]); were it missing, the read raises #GP, which
    // the kernel reports. Reading it changes nothing.
    unsafe {
        asm!("rdmsr", in("ecx") crate::timing::APIC_BASE_MSR, out("eax") low, out("edx") high,
            options(nomem, nostack, preserves_flags));
    }
    u64::from(high) << 32 | u64::from(low)
}

/// Whether `CPUID` leaf 1 reports a local interrupt controller: EDX bit 9
/// (SDM vol. 2A, "CPUID—CPU Identification", the table "Feature
/// Information Returned in the EDX Register"). Every 64-bit processor has
/// leaf 1.
pub fn has_local_apic() -> bool {
    core::arch::x86_64::__cpuid(1).edx & 1 << 9 != 0
}

/// Turns maskable interrupts on (`STI`, SDM vol. 2B). The processor takes
/// none until after the next instruction.
///
/// # Safety
///
/// Every vector a maskable interrupt can arrive at must have a gate whose
/// handler is safe to run at any instruction from here on, and the state
/// the handlers touch must be safe to touch from them.
pub unsafe fn enable_interrupts() {
    // SAFETY: by the contract. Not `nomem`: from here a handler can run
    // and change memory (its counters) between any two instructions.
    unsafe { asm!("sti", options(nostack)) }
}

/// Turns maskable interrupts off (`CLI`, SDM vol. 2A). Not `nomem`, so the
/// compiler keeps memory accesses on their side of it.
pub fn disable_interrupts() {
    // SAFETY: in ring 0 `cli` only clears `RFLAGS.IF`; no handler runs
    // after it for a maskable interrupt.
    unsafe { asm!("cli", options(nostack)) }
}

/// A hint, in a loop that waits, that it waits (`PAUSE`, SDM vol. 2B).
pub fn spin_hint() {
    core::hint::spin_loop();
}

/// The selectors in CS, DS, ES, SS, FS, GS and the task register, in that
/// order. `MOV` from a segment register and `STR` change no flags (SDM vol.
/// 2B, "MOV—Move" and "STR—Store Task Register").
pub fn selectors() -> [u16; 7] {
    let (cs, ds, es, ss, fs, gs, tr): (u16, u16, u16, u16, u16, u16, u16);
    // SAFETY: reading the selectors is allowed in any ring and changes
    // nothing.
    unsafe {
        asm!(
            "mov {0:x}, cs", "mov {1:x}, ds", "mov {2:x}, es", "mov {3:x}, ss",
            "mov {4:x}, fs", "mov {5:x}, gs", "str {6:x}",
            out(reg) cs, out(reg) ds, out(reg) es, out(reg) ss,
            out(reg) fs, out(reg) gs, out(reg) tr,
            options(nomem, nostack, preserves_flags),
        );
    }
    [cs, ds, es, ss, fs, gs, tr]
}

/// What [`mark_stack`] fills the unused stack with: "STACKMRK" read as
/// little-endian bytes.
const STACK_MARKER: u64 = u64::from_le_bytes(*b"STACKMRK");

/// Fills the kernel's stack (`STACK_BOTTOM` to `STACK_TOP`,
/// `elf/src/place.rs`) with [`STACK_MARKER`] from its lowest address up to
/// the stack pointer, so that [`stack_used`] can later find how deep it
/// went. Does nothing unless the stack pointer is on that stack.
///
/// `REP STOSQ` (SDM vol. 2B, "STOS/STOSB/STOSW/STOSD/STOSQ—Store String"
/// and "REP/REPE/REPZ/REPNE/REPNZ—Repeat String Operation Prefix") writes
/// `rax` to `rcx` words from `rdi` upwards, the direction flag being clear
/// on entry to an `asm!` block.
pub fn mark_stack() {
    // SAFETY: only the words below the stack pointer are written, and only
    // when it lies on the kernel's stack, whose pages are mapped writable
    // down to `STACK_BOTTOM`. Nothing live is below the stack pointer: the
    // kernel's target has no red zone (`disable-redzone` in the
    // `x86_64-unknown-none` target specification), so compiled code keeps
    // nothing there, and interrupts are off whenever this is called (the
    // entry check refuses `RFLAGS.IF` set, and the kernel turns it on only
    // for the timer's ticks, after the calls in `kernel_main` and
    // `start_timer`, and off again before it returns). The
    // non-maskable interrupt and the machine check, which could still
    // arrive, run on interrupt stacks of their own; any other exception is
    // reported and the kernel stops. The block pushes nothing, and
    // declares every register it changes.
    unsafe {
        asm!(
            "mov rcx, rsp",
            "cmp rcx, {top}",
            "ja 2f",
            "sub rcx, rdi",
            "jbe 2f",
            "shr rcx, 3",
            "rep stosq",
            "2:",
            top = in(reg) bismuth_elf::place::STACK_TOP,
            inout("rdi") bismuth_elf::place::STACK_BOTTOM => _,
            in("rax") STACK_MARKER,
            out("rcx") _,
            options(nostack),
        );
    }
}

/// How many bytes below `STACK_TOP` the stack has been used since
/// [`mark_stack`]: from the top to the lowest word that no longer holds
/// [`STACK_MARKER`]. `REPE SCASQ` (SDM vol. 2B, "SCAS/SCASB/SCASW/SCASD—Scan
/// String", and the `REP` prefixes) compares `rax` with the words from
/// `rdi` upwards until one differs, leaving `rdi` just past it.
pub fn stack_used() -> u64 {
    use bismuth_elf::place::{PAGE_SIZE, STACK_BOTTOM, STACK_PAGES, STACK_TOP};
    let past: u64;
    // SAFETY: reads the kernel's stack, mapped readable from `STACK_BOTTOM`
    // to `STACK_TOP`, `rcx` words of it at most, so never past the top;
    // writes no memory, pushes nothing, and declares every register it
    // changes.
    unsafe {
        asm!(
            "repe scasq",
            inout("rdi") STACK_BOTTOM => past,
            inout("rcx") STACK_PAGES * PAGE_SIZE / 8 => _,
            in("rax") STACK_MARKER,
            options(nostack, readonly),
        );
    }
    // `rdi` is eight bytes past the first word that differed, and at most
    // `STACK_TOP`.
    STACK_TOP - (past - 8)
}

/// Stops the processor for good, waking only to go back to sleep.
pub fn halt_forever() -> ! {
    loop {
        // SAFETY: `hlt` pauses the processor until the next interrupt. The
        // kernel runs in ring 0, where the instruction is allowed, and it
        // changes no memory or registers.
        unsafe { asm!("hlt", options(nomem, nostack, preserves_flags)) }
    }
}
