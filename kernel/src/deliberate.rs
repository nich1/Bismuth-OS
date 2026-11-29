//! Deliberate faults, for the boot test: with one of the kernel's `fault-*`
//! features on, the kernel makes that fault once its tables are loaded, it
//! has read the hand-off structure, checked the map of physical memory,
//! read the ACPI tables, set up its free memory, switched to its own
//! address table, mapped the local interrupt controller, run its leak
//! test, set up the interrupt controllers and let its timer tick (printing
//! the `TIMER` line) and walked the PCI buses, so every fault is taken on the kernel's own table
//! with the controllers set up, and the test checks the kernel's own
//! report of it. Interrupts are off again for every fault but
//! `fault-interrupts-on`'s, which the kernel takes with the timer left
//! running and interrupts on, once a tick has arrived. Each one that
//! is about a page's permissions shows the processor enforcing what the
//! boot stage mapped. With no such feature on, [`make_if_asked`] does
//! nothing.
//!
//! Each fault is made by one instruction in an `asm!` block, so what the
//! processor sees is exactly that instruction. If a fault did not happen,
//! the block would go on and the kernel would print its normal line, which
//! the test fails.

use core::arch::asm;
use core::hint::black_box;
use core::sync::atomic::AtomicU8;

use crate::physical::Physical;

/// The page just below the kernel's stack, which the boot stage leaves
/// unmapped (`docs/boot.md`, "How the kernel is entered").
const STACK_GUARD: u64 = 0xFFFF_FFFF_7FFE_F000;

/// A byte in the kernel's read-only segment.
static READ_ONLY: u8 = 0;
/// A byte in the kernel's writable segment, not executable: `ret`, so that
/// if it ran, the call below would come back and the kernel go on.
static NOT_CODE: AtomicU8 = AtomicU8::new(0xC3);

/// What the faults through the map of physical memory aim at.
pub struct Targets<'a> {
    /// The map.
    pub physical: &'a Physical,
    /// The free page the kernel's proof wrote to and restored.
    pub frame: u64,
    /// A 2 MiB block inside the reach that holds no memory, if any.
    pub hole: Option<u64>,
    /// Where the local interrupt controller's registers are mapped.
    pub device: u64,
}

/// Makes the fault the build's `fault-*` feature asks for, if any.
pub fn make_if_asked(targets: &Targets) {
    if cfg!(feature = "fault-run-map")
        && let Ok(address) = targets.physical.address(targets.frame, 8)
    {
        // SAFETY: the frame is free memory the proof wrote and restored
        // through the map; the tracker has it free (the leak test
        // freed every frame it took), so nothing holds it. `ret`
        // (0xC3) goes in its first byte.
        let written = unsafe { targets.physical.write_u64(targets.frame, 0xC3) };
        if written.is_ok() {
            // SAFETY: the map is never executable, so fetching from it
            // raises #PF; were it run, the `ret` comes straight back with
            // the stack pointer where it was, and the frame keeps the byte
            // written to it, free memory nothing else uses.
            unsafe { asm!("call {}", in(reg) address) }
        }
    }
    if cfg!(feature = "fault-read-hole")
        && let Some(hole) = targets.hole
        && let Ok(address) = targets.physical.address(hole, 8)
    {
        // SAFETY: a block inside the reach that holds no memory the map
        // covers is left out of the map, so the read raises #PF; only the
        // declared output register could change.
        unsafe {
            asm!("mov {}, qword ptr [{}]", out(reg) _, in(reg) address,
                options(nostack, readonly));
        }
    }
    if cfg!(feature = "fault-read-lower") {
        // SAFETY: the free frame's physical address, read as a lower-half
        // address: the firmware mapped it to itself, but the kernel's own
        // table maps nothing in the lower half, so the read raises #PF;
        // only the declared output register could change.
        unsafe {
            asm!("mov {}, qword ptr [{}]", out(reg) _, in(reg) targets.frame,
                options(nostack, readonly));
        }
    }
    if cfg!(feature = "fault-run-device") {
        // SAFETY: device mappings are never executable, so fetching from
        // the local interrupt controller's page raises #PF before anything
        // is read from it; the handler never returns.
        unsafe { asm!("call {}", in(reg) targets.device) }
    }
    if cfg!(feature = "fault-divide") {
        // SAFETY: divides by zero, which raises #DE before anything
        // changes; only `eax`, `ecx` and `edx`, declared, could change.
        unsafe {
            asm!("xor ecx, ecx", "div ecx", out("eax") _, out("ecx") _, out("edx") _,
                options(nomem, nostack));
        }
    }
    if cfg!(feature = "fault-invalid-opcode") {
        // SAFETY: `ud2` raises #UD and does nothing else.
        unsafe { asm!("ud2", options(nomem, nostack)) }
    }
    if cfg!(feature = "fault-write-read-only") {
        // SAFETY: the byte's page is mapped read-only and `takeover` has set
        // CR0.WP, so the processor refuses the write with #PF before any
        // byte changes, and the handler never returns.
        unsafe {
            asm!("mov byte ptr [{}], 1", in(reg) &raw const READ_ONLY, options(nostack));
        }
    }
    if cfg!(feature = "fault-run-data") {
        // SAFETY: the byte's page is mapped not executable, so fetching it
        // raises #PF; were it run, it is `ret`, which comes straight back
        // and changes nothing but the stack pointer, back to where it was.
        unsafe { asm!("call {}", in(reg) NOT_CODE.as_ptr()) }
    }
    if cfg!(feature = "fault-guard-page") {
        // SAFETY: reads one byte from a page that is not mapped, which
        // raises #PF; only the declared output register could change.
        unsafe {
            asm!("mov {}, byte ptr [{}]", out(reg_byte) _, in(reg) STACK_GUARD,
                options(nostack, readonly));
        }
    }
    if cfg!(feature = "fault-stack-overflow") {
        black_box(overflow(0));
    }
    if cfg!(feature = "fault-unowned-vector") {
        // SAFETY: `int 254` enters the gate of the last vector nobody owns
        // (255 is the spurious interrupt's, which returns), a kernel stub
        // that reports and never returns.
        unsafe { asm!("int 254", options(nomem)) }
    }
    if cfg!(feature = "fault-interrupts-on") {
        // The kernel left the periodic timer running and interrupts on
        // (`controllers::leave_running`). Wait, a counted loop, for one more
        // tick, so the fault below is surely taken with interrupts on and
        // ticks arriving; without one, no fault is made and the kernel's
        // normal end fails the test.
        let before = crate::vectors::ticks();
        for _ in 0..TICK_SPINS {
            if crate::vectors::ticks() != before {
                // SAFETY: `ud2` raises #UD, whose stub reports and never
                // returns; a timer interrupt may arrive just before it and
                // returns to it.
                unsafe { asm!("ud2", options(nomem, nostack)) }
            }
            core::hint::spin_loop();
        }
    }
}

/// How many turns the `fault-interrupts-on` kernel waits for a tick: each
/// is an atomic load and a `pause`, so this is far longer than the 10 ms
/// between ticks, and still ends.
const TICK_SPINS: u64 = 200_000_000;

/// Calls itself until the stack runs into its guard page, with a buffer in
/// each call so that takes a few hundred calls, not thousands.
#[allow(unconditional_recursion, reason = "it ends in a fault, as intended")]
fn overflow(depth: u64) -> u64 {
    let buffer = black_box([depth; 32]);
    overflow(depth + 1).wrapping_add(buffer[0])
}
