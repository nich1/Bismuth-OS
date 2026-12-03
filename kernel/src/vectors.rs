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
//! Two vectors return instead (those [`timing::owner`] gives as
//! `Owner::Timer` and `Owner::Spurious`, which [`stub`] maps to the
//! returning stubs): the local timer's and
//! the spurious interrupt's. Each has a stub of its own, which pushes its
//! vector number and jumps to the returning path, `bismuth_returning`:
//!
//! 1. it pushes the nine registers a System V function may change (`rax`,
//!    `rcx`, `rdx`, `rsi`, `rdi`, `r8` to `r11`), then `rbp`, which it
//!    overwrites with the stack pointer in step 2; the others (`rbx`,
//!    `rsp`, `r12` to `r15`) the function keeps
//!    by the calling convention (System V AMD64 psABI, section 3.2.1);
//!    there are no vector or x87 registers to save, since the kernel's
//!    target uses neither (`x86_64-unknown-none` is soft-float);
//! 2. it passes the vector in `rdi`, keeps the stack pointer in `rbp`,
//!    aligns the stack down to 16 bytes, so the call pushes its return
//!    address 8 below a 16-byte boundary as the convention requires, and
//!    clears the direction flag, which the convention requires clear;
//!    it captures the live flags immediately after `cld`, and if DF is
//!    still set, poisons saved `rax` for the probe and clears DF before
//!    Rust runs, so a missing production `cld` fails safely;
//! 3. it calls [`interrupt`], then gives the nine registers it saved for
//!    the call a pattern (all ones), so that a register it stopped saving
//!    comes back wrong to the self-test below whatever the call left in it;
//! 4. it puts the stack pointer back from `rbp`, pops the ten registers,
//!    drops the vector and returns with `iretq`, which restores `RIP`,
//!    `CS`, `RFLAGS` (the interrupt and direction flags with it), `RSP` and
//!    `SS` from the processor's frame (SDM vol. 3A, "Interrupt and
//!    Exception Handling", "Returning from an Interrupt or Exception
//!    Handler" and "64-Bit Mode Stack Frame"; vol. 2A, "IRET/
//!    IRETD/IRETQ").
//!
//! Its contract: it is entered only through an interrupt gate (interrupts
//! off), in ring 0, from kernel code, on the stack in use (the gates name
//! no interrupt stack), with the processor's five-word frame and no error
//! code; the code it interrupted keeps nothing below its stack pointer
//! (the kernel's target has no red zone); [`interrupt`] does not unwind
//! (the kernel aborts on a panic) and leaves `rbx`, `rbp` and `r12` to
//! `r15` as it found them. 96 bytes are pushed below the processor's frame
//! before the call: the vector, ten registers and the return address. The
//! alignment adds nothing: in 64-bit mode the processor aligns the stack
//! pointer down to 16 bytes before it pushes its five words (SDM vol. 3A,
//! "64-Bit Mode Stack Frame"), which leave it 8 past a multiple of 16; the
//! eleven pushes bring it back to one, so the `and` never changes it. It
//! stays as a cheap safeguard, should the pushes change. A fault inside the
//! handler goes through its own vector's stub as any other, on the same
//! stack, and is reported with the handler's `RIP`.
//!
//! The self-test, [`check_return_path`], loads every general register but
//! `rsp` with a known value and sets DF and every arithmetic flag, raises `int
//! 255`, and requires all of them and the stack pointer back as they were,
//! the spurious count one higher and no end of interrupt sent; the kernel
//! runs it before interrupts are first turned on. [`check_tick_return`]
//! does the same across a real tick, with `hlt`, once the ticks are
//! counted. Both set DF only inside assembly, capture the returned flags
//! before clearing DF, and leave it clear on return to Rust.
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
// interrupted goes on with every register and flag as it was. If the live
// DF check fails, saved rax is deliberately poisoned for the self-test,
// but the fallback cld still satisfies the Rust entry contract.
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
    // Observe the production `cld` before any Rust runs. With ten saved
    // registers, `rbp` points at saved rbp and saved rax is nine words up.
    // Poison that register on failure so either probe rejects the return;
    // the fallback `cld` keeps even that broken path safe to call Rust.
    "pushfq",
    "popq %rax",
    "testq ${direction}, %rax",
    "jz 2f",
    "movq $-1, 72(%rbp)",
    "cld",
    "2:",
    "call {interrupt}",
    // Every register the path saved, but `rbp`, which holds the stack
    // pointer, given a pattern before it is restored: a safeguard, so that
    // a register the path stopped saving comes back wrong to
    // `check_return_path` whatever `interrupt` happened to leave in it.
    "movq $-1, %rax",
    "movq $-1, %rcx",
    "movq $-1, %rdx",
    "movq $-1, %rsi",
    "movq $-1, %rdi",
    "movq $-1, %r8",
    "movq $-1, %r9",
    "movq $-1, %r10",
    "movq $-1, %r11",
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
    direction = const DIRECTION_FLAG,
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
/// How many times the handler has asked to end an interrupt, so that
/// [`check_return_path`] can see the spurious vector asks for none.
static END_OF_INTERRUPTS: AtomicU64 = AtomicU64::new(0);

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
        end_of_interrupt();
    } else {
        SPURIOUS.fetch_add(1, Ordering::Relaxed);
    }
}

/// Counts an end of interrupt, then sends it once [`arm_end_of_interrupt`]
/// has given the register: counted either way, so that one asked for
/// before the register is armed, as by `int 255` in
/// [`check_return_path`], is seen too.
fn end_of_interrupt() {
    END_OF_INTERRUPTS.fetch_add(1, Ordering::Relaxed);
    let at = END_OF_INTERRUPT.load(Ordering::Relaxed);
    if at != 0 {
        // SAFETY: a non-zero value is one `arm_end_of_interrupt` stored:
        // the end-of-interrupt register of the local interrupt controller,
        // inside its device mapping, which is never unmapped, present,
        // writable and uncached, 4-aligned. Only the timer's handler calls
        // this, while a timer interrupt is in service, so the write ends
        // it, as the controller asks; it changes nothing else.
        unsafe { (at as *mut u32).write_volatile(0) };
    }
}

/// The arithmetic flags in `RFLAGS`: carry (bit 0), parity (2), auxiliary
/// carry (4), zero (6), sign (7) and overflow (11) (SDM vol. 1, "EFLAGS
/// Register").
const ARITHMETIC_FLAGS: u64 = 1 | 1 << 2 | 1 << 4 | 1 << 6 | 1 << 7 | 1 << 11;
/// Direction flag, bit 10 (SDM vol. 1, "EFLAGS Register"). System V
/// AMD64 psABI section 3.2.1 requires it clear at function entry and return.
const DIRECTION_FLAG: u64 = 1 << 10;
const RETURN_FLAGS: u64 = ARITHMETIC_FLAGS | DIRECTION_FLAG;

/// How many words a probe sends and gets back: the sixteen general
/// registers but `rsp`, in the order `rax`, `rbx`, `rcx`, `rdx`, `rsi`,
/// `rdi`, `rbp`, `r8` to `r15`; then `RFLAGS` (sent as all its arithmetic
/// flags and DF set); then the stack pointer.
const PROBE_WORDS: usize = 17;
/// Where `RFLAGS` and the stack pointer are among them.
const PROBE_FLAGS: usize = 15;
const PROBE_STACK: usize = 16;

/// Loads every general register but `rsp` with a known value from the
/// words at `rdi` and sets DF and every arithmetic flag, records the stack
/// pointer in the words' last slot, runs `$fire`, then stores every
/// register, `RFLAGS` and the stack pointer as they came back into the
/// words at `rsi`. `rbx` and `rbp` cannot be operands, so the block saves
/// and restores them itself, on the stack, with the pointer for the words
/// back; every other register is declared changed. The returned flags are
/// captured before `cld`, so DF restoration is tested while Rust sees DF clear.
macro_rules! probe {
    ($fire:literal, $sent:expr, $back:expr) => {
        asm!(
            "push rbx",
            "push rbp",
            "push rsi",
            "pushfq",
            "or qword ptr [rsp], {flags}",
            "popfq",
            "mov [rdi + 128], rsp",
            "mov rax, [rdi]",
            "mov rbx, [rdi + 8]",
            "mov rcx, [rdi + 16]",
            "mov rdx, [rdi + 24]",
            "mov rsi, [rdi + 32]",
            "mov rbp, [rdi + 48]",
            "mov r8, [rdi + 56]",
            "mov r9, [rdi + 64]",
            "mov r10, [rdi + 72]",
            "mov r11, [rdi + 80]",
            "mov r12, [rdi + 88]",
            "mov r13, [rdi + 96]",
            "mov r14, [rdi + 104]",
            "mov r15, [rdi + 112]",
            "mov rdi, [rdi + 40]",
            $fire,
            "pushfq",
            "cld",
            "push rdi",
            "mov rdi, [rsp + 16]",
            "mov [rdi], rax",
            "mov [rdi + 8], rbx",
            "mov [rdi + 16], rcx",
            "mov [rdi + 24], rdx",
            "mov [rdi + 32], rsi",
            "mov [rdi + 48], rbp",
            "mov [rdi + 56], r8",
            "mov [rdi + 64], r9",
            "mov [rdi + 72], r10",
            "mov [rdi + 80], r11",
            "mov [rdi + 88], r12",
            "mov [rdi + 96], r13",
            "mov [rdi + 104], r14",
            "mov [rdi + 112], r15",
            "pop rax",
            "mov [rdi + 40], rax",
            "pop rax",
            "mov [rdi + 120], rax",
            "mov [rdi + 128], rsp",
            "add rsp, 8",
            "pop rbp",
            "pop rbx",
            flags = const RETURN_FLAGS,
            inout("rdi") $sent => _,
            inout("rsi") $back => _,
            out("rax") _,
            out("rcx") _,
            out("rdx") _,
            out("r8") _,
            out("r9") _,
            out("r10") _,
            out("r11") _,
            out("r12") _,
            out("r13") _,
            out("r14") _,
            out("r15") _,
        )
    };
}

/// What a probe fires.
#[derive(Clone, Copy)]
enum Fire {
    /// `int 255`, the spurious vector's gate, with interrupts off.
    Spurious,
    /// `hlt`, with interrupts on and the periodic timer running: the next
    /// interrupt, a tick, wakes it.
    Tick,
}

/// Fires `fire` with a known value in every general register and every
/// arithmetic flag and DF set, and says whether all of them and the stack pointer
/// came back as they were.
fn registers_survive(fire: Fire) -> bool {
    let mut sent: [u64; PROBE_WORDS] =
        core::array::from_fn(|i| 0x5EED_0000_0000_0000 | ((i as u64 + 1) * 0x0101_0101));
    let mut back = [0u64; PROBE_WORDS];
    let (to, from) = (sent.as_mut_ptr(), back.as_mut_ptr());
    // SAFETY: the block reads the 15 words at `to` and writes its slot 16,
    // and writes the 17 words at `from`, both arrays of `PROBE_WORDS`
    // words here; it puts `rbx`, `rbp` and the stack pointer back and
    // declares every other register it changes. `int 255` enters the
    // spurious interrupt's gate and `hlt` lets the next interrupt in; both
    // lead to the returning path, which saves and restores what it or its
    // call may change and comes back here with `iretq`, flags as they
    // were (SDM vol. 3A sections 7.12.1 and 7.12.1.3). DF is set only
    // within assembly; the returning path checks and clears it before its
    // Rust call. This block captures the restored flags, then clears DF
    // before leaving assembly, as System V AMD64 psABI section 3.2.1
    // requires. Not `nostack`: the block pushes, the processor pushes its frame
    // below the stack pointer, and the path pushes more.
    unsafe {
        match fire {
            Fire::Spurious => probe!("int 255", to, from),
            Fire::Tick => probe!("hlt", to, from),
        }
    }
    let registers = back[..PROBE_FLAGS] == sent[..PROBE_FLAGS];
    let flags = back[PROBE_FLAGS] & RETURN_FLAGS == RETURN_FLAGS;
    let stack = back[PROBE_STACK] == sent[PROBE_STACK];
    registers && flags && stack
}

/// Raises `int 255` with a known value in every general register and
/// every arithmetic flag and DF set, and says whether it came back with the
/// spurious count one higher, every register, the stack pointer and the
/// flags as they were, and no end of interrupt sent (the controller sets no
/// in-service bit for a spurious interrupt, so one would end another
/// interrupt). Run with interrupts off, so no real interrupt can be counted
/// with it.
pub fn check_return_path() -> bool {
    let spurious = SPURIOUS.load(Ordering::Relaxed);
    let ends = END_OF_INTERRUPTS.load(Ordering::Relaxed);
    let survived = registers_survive(Fire::Spurious);
    survived
        && SPURIOUS.load(Ordering::Relaxed) == spurious + 1
        && END_OF_INTERRUPTS.load(Ordering::Relaxed) == ends
}

/// Waits with `hlt` for the next interrupt with a known value in every
/// general register and every arithmetic flag and DF set, and says whether a tick
/// came and the code it interrupted got every register, the stack pointer
/// and the flags back. Call it only with interrupts on and the periodic
/// timer running: with no interrupt to come, it never returns.
pub fn check_tick_return() -> bool {
    let ticks = TICKS.load(Ordering::Relaxed);
    let survived = registers_survive(Fire::Tick);
    survived && TICKS.load(Ordering::Relaxed) > ticks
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
