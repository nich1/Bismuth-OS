//! The kernel's way in when the processor raises an exception or takes an
//! interrupt: one entry stub per vector, 0 to 255, that makes the stack the
//! same [`Frame`] whatever the vector, then one Rust handler that reports
//! it and stops.
//!
//! The stubs are assembled by a `.rept` loop from [`ERROR_CODE_VECTORS`],
//! the mask built from the library's exception table, so which vectors get
//! the stub's zero comes from that table alone. Each stub:
//!
//! 1. pushes a zero, unless the processor pushed an error code;
//! 2. pushes its vector number;
//! 3. jumps to the common stub, which passes the stack pointer, now the
//!    frame's address, to [`report`] with the stack aligned and the
//!    direction flag clear, as a System V function expects.
//!
//! These stubs never return, so they restore no registers and run no
//! `iretq`; the general-purpose registers are not saved. Their addresses go
//! into a table, `bismuth_vector_stubs`.
//!
//! Two vectors return instead (`timing::returns`): the local timer's and
//! the spurious interrupt's. Each has a stub of its own, which pushes its
//! vector number and jumps to the returning path, `bismuth_returning`:
//!
//! 1. it pushes the nine registers a System V function may change (`rax`,
//!    `rcx`, `rdx`, `rsi`, `rdi`, `r8` to `r11`) and `rbp`, which it uses;
//!    the others (`rbx`, `rsp`, `rbp`, `r12` to `r15`) the function keeps
//!    by the calling convention (System V AMD64 psABI, section 3.2.1);
//!    there are no vector or x87 registers to save, since the kernel's
//!    target uses neither (`x86_64-unknown-none` is soft-float);
//! 2. it passes the vector in `rdi`, keeps the stack pointer in `rbp`,
//!    aligns the stack down to 16 bytes, so the call pushes its return
//!    address 8 below a 16-byte boundary as the convention requires, and
//!    clears the direction flag, which the convention requires clear;
//! 3. it calls [`interrupt`], then puts the stack pointer back from `rbp`,
//!    pops the ten registers, drops the vector and returns with `iretq`,
//!    which restores `RIP`, `CS`, `RFLAGS` (the interrupt and direction
//!    flags with it), `RSP` and `SS` from the processor's frame (SDM vol.
//!    3A, "Interrupt and Exception Handling", "Returning from an Interrupt
//!    or Exception Handler" and "64-Bit Mode Stack Frame"; vol. 2A, "IRET/
//!    IRETD/IRETQ").
//!
//! Its contract: it is entered only through an interrupt gate (interrupts
//! off), in ring 0, from kernel code, on the stack in use (the gates name
//! no interrupt stack), with the processor's five-word frame and no error
//! code; the code it interrupted keeps nothing below its stack pointer
//! (the kernel's target has no red zone); [`interrupt`] does not unwind
//! (the kernel aborts on a panic) and leaves `rbx`, `rbp` and `r12` to
//! `r15` as it found them. At most 136 bytes are pushed below the
//! processor's frame before the call: the vector, ten registers, up to 8
//! bytes of alignment and the return address. A fault inside the handler
//! goes through its own vector's stub as any other, on the same stack, and
//! is reported with the handler's `RIP`.
//!
//! The block is in AT&T syntax, where `$` marks a number to push, so the
//! loop's counter cannot be mistaken for a memory operand.

use core::arch::{asm, global_asm};
use core::sync::atomic::{AtomicU64, Ordering};

use crate::fault::{ERROR_CODE_VECTORS, Frame};
use crate::timing::{self, Owner, SPURIOUS_VECTOR, TIMER_VECTOR};
use crate::{cpu, device, serial};

/// How many vectors there are, each with a stub.
pub const VECTORS: usize = 256;

// SAFETY (of what the returning path does): as the module's documentation
// says, each stub is entered only through its interrupt gate with the
// processor's frame and no error code; the path saves every register the
// call may change, calls `interrupt` with the stack aligned and the
// direction flag clear, restores them all and the stack pointer, drops the
// one word its stub pushed and returns with `iretq`, so the code
// interrupted goes on with every register and flag as it was.
global_asm!(
    ".pushsection .rodata.bismuth_returning_stubs, \"a\"",
    ".balign 8",
    ".globl bismuth_returning_stubs",
    "bismuth_returning_stubs:",
    ".quad bismuth_timer_entry",
    ".quad bismuth_spurious_entry",
    ".popsection",
    ".pushsection .text.bismuth_returning, \"ax\"",
    "bismuth_timer_entry:",
    "pushq ${timer}",
    "jmp bismuth_returning",
    "bismuth_spurious_entry:",
    "pushq ${spurious}",
    "jmp bismuth_returning",
    "bismuth_returning:",
    "pushq %rax",
    "pushq %rcx",
    "pushq %rdx",
    "pushq %rsi",
    "pushq %rdi",
    "pushq %r8",
    "pushq %r9",
    "pushq %r10",
    "pushq %r11",
    "pushq %rbp",
    "movq 80(%rsp), %rdi",
    "movq %rsp, %rbp",
    "andq $-16, %rsp",
    "cld",
    "call {interrupt}",
    "movq %rbp, %rsp",
    "popq %rbp",
    "popq %r11",
    "popq %r10",
    "popq %r9",
    "popq %r8",
    "popq %rdi",
    "popq %rsi",
    "popq %rdx",
    "popq %rcx",
    "popq %rax",
    "addq $8, %rsp",
    "iretq",
    ".popsection",
    timer = const TIMER_VECTOR,
    spurious = const SPURIOUS_VECTOR,
    interrupt = sym interrupt,
    options(att_syntax),
);

// SAFETY (of what the stubs do): each is entered only through its gate,
// with the processor's frame on the stack. It pushes two words below it and
// calls `report`, which never returns. The common stub then aligns the
// stack down, staying on the same stack.
global_asm!(
    ".pushsection .rodata.bismuth_vector_stubs, \"a\"",
    ".balign 8",
    ".globl bismuth_vector_stubs",
    "bismuth_vector_stubs:",
    ".popsection",
    ".pushsection .text.bismuth_vectors, \"ax\"",
    ".set bismuth_vector, 0",
    ".rept {vectors}",
    "2:",
    ".if bismuth_vector >= 32",
    "pushq $0",
    ".elseif (({mask} >> bismuth_vector) & 1) == 0",
    "pushq $0",
    ".endif",
    "pushq $bismuth_vector",
    "jmp bismuth_vector_common",
    // Record this stub's address in the table.
    ".pushsection .rodata.bismuth_vector_stubs, \"a\"",
    ".quad 2b",
    ".popsection",
    ".set bismuth_vector, bismuth_vector + 1",
    ".endr",
    "bismuth_vector_common:",
    "movq %rsp, %rdi",
    "andq $-16, %rsp",
    "cld",
    "call {report}",
    "ud2",
    ".popsection",
    vectors = const VECTORS,
    mask = const ERROR_CODE_VECTORS,
    report = sym report,
    options(att_syntax),
);

unsafe extern "C" {
    /// The address of each vector's stub, by vector, filled in by the
    /// assembler above.
    static bismuth_vector_stubs: [u64; VECTORS];
    /// The addresses of the timer's and the spurious interrupt's returning
    /// stubs, in that order, filled in by the assembler above.
    static bismuth_returning_stubs: [u64; 2];
}

/// The address of `vector`'s entry stub, or `None` past the last vector:
/// the returning stub for the timer and the spurious interrupt, the one
/// that reports and stops for every other vector.
pub fn stub(vector: usize) -> Option<u64> {
    // SAFETY: both tables are in read-only memory, written by the assembler
    // and linker, never by anything at run time; the first has `VECTORS`
    // entries, one per `.rept` turn above, the second two, one per `.quad`.
    let (stubs, returning) = unsafe { (&bismuth_vector_stubs, &bismuth_returning_stubs) };
    let [timer, spurious] = *returning;
    match u8::try_from(vector).map(timing::owner) {
        Ok(Owner::Timer) => Some(timer),
        Ok(Owner::Spurious) => Some(spurious),
        _ => stubs.get(vector).copied(),
    }
}

/// Timer interrupts taken since boot. An atomic, so the handler and the
/// code it interrupts never see it half-written.
static TICKS: AtomicU64 = AtomicU64::new(0);
/// Spurious interrupts taken since boot, the kernel's own `int 255`
/// among them.
static SPURIOUS: AtomicU64 = AtomicU64::new(0);
/// The address of the local interrupt controller's end-of-interrupt
/// register, once [`arm_end_of_interrupt`] has stored it; 0 until then.
static END_OF_INTERRUPT: AtomicU64 = AtomicU64::new(0);

/// The timer interrupts taken so far.
pub fn ticks() -> u64 {
    TICKS.load(Ordering::Relaxed)
}

/// The spurious interrupts taken so far.
pub fn spurious() -> u64 {
    SPURIOUS.load(Ordering::Relaxed)
}

/// Gives the timer's handler the local interrupt controller's
/// end-of-interrupt register (offset B0h, SDM vol. 3A, "End-of-Interrupt
/// (EOI)"), checked inside `lapic`'s mapping. Refused, with nothing
/// stored, as [`device::Registers::register_address`] refuses.
///
/// # Safety
///
/// `lapic` must be the mapping of this processor's local interrupt
/// controller's registers, in xAPIC mode. Device mappings are never
/// unmapped, so the address stays good.
pub unsafe fn arm_end_of_interrupt(
    lapic: &device::Registers,
) -> Result<(), crate::space::DeviceError> {
    let at = lapic.register_address(bismuth_apic::local::END_OF_INTERRUPT as u64)?;
    END_OF_INTERRUPT.store(at, Ordering::Relaxed);
    Ok(())
}

/// The Rust half of the returning path: counts the interrupt, and for the
/// timer ends it by writing 0 to the end-of-interrupt register (SDM vol.
/// 3A, "End-of-Interrupt (EOI)"). The spurious interrupt is not ended: the
/// controller sets no in-service bit for it (SDM vol. 3A, "Spurious
/// Interrupt"), and an end of interrupt would end another one. Touches
/// only atomics and that register.
extern "sysv64" fn interrupt(vector: u64) {
    if vector == u64::from(TIMER_VECTOR) {
        TICKS.fetch_add(1, Ordering::Relaxed);
        let at = END_OF_INTERRUPT.load(Ordering::Relaxed);
        if at != 0 {
            // SAFETY: a non-zero value is one `arm_end_of_interrupt` stored:
            // the end-of-interrupt register of the local interrupt
            // controller, inside its device mapping, which is never
            // unmapped, present, writable and uncached, 4-aligned. A timer
            // interrupt is in service while this runs, so the write ends
            // it, as the controller asks; it changes nothing else.
            unsafe { (at as *mut u32).write_volatile(0) };
        }
    } else {
        SPURIOUS.fetch_add(1, Ordering::Relaxed);
    }
}

/// Raises `int 255` with a known value in every register the returning
/// path saves and the convention lets the handler change, and says whether
/// it came back with the spurious count one higher and every one of them,
/// and `r12` to `r15`, as they were. Run with interrupts off, so no real
/// spurious interrupt can be counted with it.
pub fn check_return_path() -> bool {
    let before = SPURIOUS.load(Ordering::Relaxed);
    let sent: [u64; 13] =
        core::array::from_fn(|i| 0x5EED_0000_0000_0000 | ((i as u64 + 1) * 0x1111));
    let mut back = sent;
    let [a, c, d, si, di, r8, r9, r10, r11, r12, r13, r14, r15] = &mut back;
    // SAFETY: `int 255` enters the spurious interrupt's gate, which leads
    // to the returning path: it saves and restores every register it or
    // its call may change and returns here with `iretq`, flags as they
    // were. The registers are all declared. Not `nostack`: the processor
    // pushes its frame below the stack pointer, and the path pushes more.
    unsafe {
        asm!(
            "int 255",
            inout("rax") * a,
            inout("rcx") * c,
            inout("rdx") * d,
            inout("rsi") * si,
            inout("rdi") * di,
            inout("r8") * r8,
            inout("r9") * r9,
            inout("r10") * r10,
            inout("r11") * r11,
            inout("r12") * r12,
            inout("r13") * r13,
            inout("r14") * r14,
            inout("r15") * r15,
        );
    }
    SPURIOUS.load(Ordering::Relaxed) == before + 1 && back == sent
}

/// The handler every stub calls: prints the kernel's fault line on the
/// serial port and stops through the kernel's failure path.
extern "sysv64" fn report(frame: *const Frame) -> ! {
    // SAFETY: only the common stub calls this, with the address of the
    // seven words its vector's stub and the processor have just pushed,
    // which is a `Frame`; nothing else writes them while this runs.
    let frame = unsafe { frame.read() };
    let serial = serial::Com1::init();
    crate::fault::write_report(&frame, cpu::cr2(), &mut |text| serial.write_str(text));
    crate::stop_failed()
}
