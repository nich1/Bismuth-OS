//! The decisions behind the kernel's first interrupts, apart from the reads
//! and writes they take (`docs/kernel.md`, "The interrupt controllers",
//! "Calibrating the timer", "The interrupt path" and "Who owns which
//! vector"): the vector table; the check of `IA32_APIC_BASE`; what the
//! local interrupt controller is written with, in what order, and what it
//! must read back; which non-maskable interrupt entries of the MADT apply
//! to the processor running; which other local entries exist and how they
//! are masked; the refusal of a vector in service or requested before
//! interrupts are turned on; the I/O interrupt controllers the MADT lists
//! and the writes that mask their inputs; the reading of the HPET's table
//! and the check of its base; the value that turns an HPET timer's
//! interrupt off; the reading of a 64-bit counter in halves; the reference
//! clocks' counters, wrapping, and the refusal of one that goes backwards
//! or stops; the comparison of the HPET with the interval timer; the
//! counted waits and the counting of the ticks; the calibration
//! arithmetic and the choice among its measurements; the periodic count; the floor the ticks' time is held to;
//! and the lines. `kernel/src/controllers.rs` makes the reads and writes.
//!
//! This file has no hardware code, so `xtask` also compiles it on the
//! development machine (with `#[path]`) and runs the tests at the bottom.

// `xtask` tests the decisions; some helpers only the kernel calls.
#![cfg_attr(test, allow(dead_code))]

use bismuth_acpi::{Entry, Madt};
use bismuth_apic::{
    Divide, ErrorEntry, Lint, LintDelivery, PinPolarity, Redirection, Spurious, Timer, TimerMode,
    TriggerMode, Vector, local,
};
use bismuth_timers::{Rate, Rounding, hpet};

use crate::acpi::Line;

// Who owns which vector. The processor's exceptions are 0 to 31 (SDM vol.
// 3A, "Interrupt and Exception Handling", "Exception and Interrupt
// Vectors"); the rest are the kernel's to give out.

/// The first of the sixteen vectors the two legacy 8259 controllers are
/// moved to, 32 to 47, before they are masked. Nothing is expected there:
/// both are masked, and the local controller's LINT0, which the primary's
/// output reaches, is masked too. One that came would be a fault report.
pub const LEGACY_BASE: u8 = 0x20;
/// The local controller's timer: the one vector of the sixteen from 48
/// that is in use, so the timer's priority class (the vector's high four
/// bits, SDM vol. 3A, "Task and Processor Priorities") is 3.
pub const TIMER_VECTOR: u8 = 0x30;
/// The local controller's error entry, which stays masked: were it
/// delivered, it would be a fault report.
pub const ERROR_VECTOR: u8 = 0x31;
/// The spurious interrupt, 255: the `bismuth-apic` library keeps it for
/// that ([`Vector::SPURIOUS`]), and its low four bits are all ones, which
/// is what P6 and Pentium processors force them to (SDM vol. 3A, "Spurious
/// Interrupt"). The kernel does not rely on newer processors letting those
/// bits be written: 255 reads back the same either way.
pub const SPURIOUS_VECTOR: u8 = 0xFF;

/// Who a vector belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Owner {
    /// 0 to 31: the processor's exceptions, each a fault report.
    Exception,
    /// 32 to 47: the legacy controllers', masked.
    Legacy,
    /// The local timer: counted, ended, returned from.
    Timer,
    /// The local error entry, masked.
    LocalError,
    /// The spurious interrupt: returned from, never ended.
    Spurious,
    /// Nobody: a fault report.
    Unassigned,
}

/// Who owns `vector`.
pub fn owner(vector: u8) -> Owner {
    match vector {
        0..32 => Owner::Exception,
        TIMER_VECTOR => Owner::Timer,
        ERROR_VECTOR => Owner::LocalError,
        SPURIOUS_VECTOR => Owner::Spurious,
        v if (LEGACY_BASE..LEGACY_BASE + 16).contains(&v) => Owner::Legacy,
        _ => Owner::Unassigned,
    }
}

/// `IA32_APIC_BASE`, MSR 1Bh (SDM vol. 4, "Model-Specific Registers";
/// vol. 3A, "Local APIC Status and Location").
pub const APIC_BASE_MSR: u32 = 0x1B;
/// Bit 8: this is the bootstrap processor.
const APIC_BSP: u64 = 1 << 8;
/// Bit 10: x2APIC mode (SDM vol. 3A, "x2APIC Mode"), where the registers
/// are reached as MSRs and the memory interface is off.
const APIC_X2APIC: u64 = 1 << 10;
/// Bit 11: the local controller is enabled globally.
const APIC_ENABLED: u64 = 1 << 11;
/// Bits 51:12: the registers' physical base, as wide as the processor's
/// physical addresses go (at most 52 bits; the bits above its width read
/// as zero).
const APIC_BASE: u64 = 0x000F_FFFF_FFFF_F000;

/// Why the interrupt controllers could not be set up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InterruptError {
    /// `CPUID` leaf 1 says the processor has no local controller (EDX bit
    /// 9 clear; SDM vol. 2A, "CPUID", "Feature Information").
    NoLocalApic,
    /// `IA32_APIC_BASE`, this value, has the global enable bit clear.
    Disabled(u64),
    /// `IA32_APIC_BASE`, this value, has x2APIC mode on.
    X2Apic(u64),
    /// The controller's base in `IA32_APIC_BASE` is not the address the
    /// ACPI tables give.
    Elsewhere {
        /// The base the register holds.
        msr: u64,
        /// The address the tables give, the override applied.
        tables: u64,
    },
    /// A non-maskable interrupt entry for this processor names this input,
    /// not LINT0 or LINT1.
    NmiInput(u8),
    /// A non-maskable interrupt entry for this processor has reserved
    /// polarity or trigger flags.
    NmiFlags,
    /// The local controller's register at this offset read back this, not
    /// what was written.
    ReadBack {
        /// The register's offset.
        offset: u64,
        /// What it read.
        read: u32,
    },
    /// The legacy controllers' masks read back these, not all ones.
    LegacyMasks(u8, u8),
    /// `int 255` did not come back through the returning path as it must:
    /// the spurious count did not go up by one, a general register, the
    /// stack pointer or an arithmetic flag changed, or the handler wrote
    /// the end-of-interrupt register for it.
    ReturnPath,
    /// A timer tick taken while every general register held a known value
    /// did not come back with them, the stack pointer and the arithmetic
    /// flags as they were, or no tick came.
    ReturnPathTick,
    /// The local controller has these vectors in service or requested
    /// before interrupts are turned on: bit `n` of word `n / 32` is vector
    /// `n`, as the in-service and request registers lay them out.
    Pending {
        /// The in-service register's eight words.
        in_service: [u32; 8],
        /// The interrupt request register's eight words.
        requested: [u32; 8],
    },
    /// The I/O controller at this address says it has this many inputs,
    /// more than the 120 whose registers an 8-bit index reaches.
    IoInputs {
        /// Its physical address.
        address: u64,
        /// The inputs it states.
        inputs: u64,
    },
    /// The I/O controller at this address has this input not masked after
    /// it was written masked.
    IoNotMasked {
        /// Its physical address.
        address: u64,
        /// The input.
        input: u64,
    },
}

/// Checks `IA32_APIC_BASE`, `msr`, against the address the ACPI tables
/// give, `tables`: the controller must be enabled, not in x2APIC mode, and
/// its base must be that address. Says whether this is the bootstrap
/// processor.
pub fn check_apic_base(msr: u64, tables: u64) -> Result<bool, InterruptError> {
    if msr & APIC_ENABLED == 0 {
        return Err(InterruptError::Disabled(msr));
    }
    if msr & APIC_X2APIC != 0 {
        return Err(InterruptError::X2Apic(msr));
    }
    let base = msr & APIC_BASE;
    if base != tables {
        return Err(InterruptError::Elsewhere { msr: base, tables });
    }
    Ok(msr & APIC_BSP != 0)
}

/// The local controller's ID register's value as the processor's local
/// APIC ID: bits 31:24 (SDM vol. 3A, "Local APIC ID").
pub fn apic_id(register: u32) -> u8 {
    (register >> 24) as u8
}

/// The LINT entries' values when no non-maskable interrupt entry applies:
/// LINT0, where the legacy primary's output arrives, as ExtINT, masked;
/// LINT1 as NMI, masked.
const LINT0_MASKED: Lint = Lint {
    delivery: LintDelivery::ExtInt,
    polarity: PinPolarity::ActiveHigh,
    trigger: TriggerMode::Edge,
    masked: true,
};
const LINT1_MASKED: Lint = Lint {
    delivery: LintDelivery::Nmi,
    polarity: PinPolarity::ActiveHigh,
    trigger: TriggerMode::Edge,
    masked: true,
};

/// The LINT0 and LINT1 entries for the processor whose local APIC ID is
/// `apic_id`, from the MADT's local APIC NMI entries (type 4, ACPI 6.5,
/// section 5.2.12.7): an entry applies if its processor UID is 0xFF (all of
/// them) or the UID of the local APIC entry with this ID. An input such an
/// entry names gets the NMI entry the `bismuth-apic` library builds from
/// it, unmasked, the first such entry for each input; the other input stays
/// masked. The newer form for x2APIC processors (type 10, section
/// 5.2.12.13, which the reader returns as `LocalX2ApicNmi` and the ACPI
/// line counts) is not acted on: it names processors by the 32-bit UID of
/// their x2APIC entries, and this processor runs in xAPIC mode with an
/// 8-bit ID. Once x2APIC mode is supported, a processor's UID comes from
/// its type 9 entry when it has one, the type 10 entries whose UID is
/// 0xFFFF_FFFF or that one apply to it as type 4 entries do here, and the
/// LINT entries they set are written through the x2APIC's model-specific
/// registers rather than the memory mapping.
pub fn lint_entries(madt: &Madt, apic_id: u8) -> Result<[Lint; 2], InterruptError> {
    let uid = madt.entries().find_map(|entry| match entry {
        Entry::LocalApic {
            processor_uid,
            apic_id: id,
            ..
        } if id == apic_id => Some(processor_uid),
        _ => None,
    });
    let mut lints = [None, None];
    for entry in madt.entries() {
        if let Entry::LocalApicNmi {
            processor_uid,
            flags,
            lint,
        } = entry
            && (processor_uid == 0xFF || Some(processor_uid) == uid)
        {
            let (offset, entry) =
                Lint::from_acpi_nmi(lint, flags).map_err(|error| match error {
                    bismuth_apic::Error::ReservedFlags => InterruptError::NmiFlags,
                    _ => InterruptError::NmiInput(lint),
                })?;
            let slot = usize::from(offset == local::LVT_LINT1);
            if let Some(slot @ None) = lints.get_mut(slot) {
                *slot = Some(entry);
            }
        }
    }
    let [lint0, lint1] = lints;
    Ok([lint0.unwrap_or(LINT0_MASKED), lint1.unwrap_or(LINT1_MASKED)])
}

/// The timer's divisor: the controller's clock divided by 16 before it
/// counts.
pub const DIVISOR: u32 = 16;

/// How many writes [`local_writes`] gives.
pub const LOCAL_WRITES: usize = 9;

/// The local controller's writes, in order, as (offset, value): the task
/// priority to 0, so every interrupt class is let through; the
/// spurious-interrupt register with its vector and the software enable,
/// before any local entry is unmasked (while software-disabled, the mask
/// bits stay set: SDM vol. 3A, "Spurious Interrupt" and "Local Vector
/// Table"); the timer's entry one-shot and masked, its initial count 0,
/// which stops it whatever the firmware left it doing, and its divisor;
/// the error entry, masked; LINT0 and LINT1 as [`lint_entries`] says; and
/// the error status register, written before it is read.
pub fn local_writes(lints: [Lint; 2]) -> [(usize, u32); LOCAL_WRITES] {
    let [lint0, lint1] = lints;
    let timer = Timer {
        vector: vector(TIMER_VECTOR),
        mode: TimerMode::OneShot,
        masked: true,
    };
    let error = ErrorEntry {
        vector: vector(ERROR_VECTOR),
        masked: true,
    };
    [
        (local::TASK_PRIORITY, 0),
        (
            local::SPURIOUS,
            Spurious {
                vector: Vector::SPURIOUS,
                enabled: true,
            }
            .encode(),
        ),
        (local::LVT_TIMER, timer.encode()),
        (local::TIMER_INITIAL_COUNT, 0),
        (local::TIMER_DIVIDE, divide_code()),
        (local::LVT_ERROR, error.encode()),
        (local::LVT_LINT0, lint0.encode()),
        (local::LVT_LINT1, lint1.encode()),
        (local::ERROR_STATUS, 0),
    ]
}

/// `number` as a vector the library accepts; the constants above are all
/// from 32 to 254, as the test checks.
fn vector(number: u8) -> Vector {
    Vector::new(number).unwrap_or(Vector::SPURIOUS)
}

/// The divide configuration register's code for 16, 0011b (SDM vol. 3A,
/// "APIC Timer", the figure "Divide Configuration Register"), for the case
/// the library cannot reach: it takes 16, as the test checks.
const DIVIDE_BY_16: u32 = 0b0011;

/// The divide configuration register's value for [`DIVISOR`].
pub fn divide_code() -> u32 {
    Divide::new(DIVISOR).map_or(DIVIDE_BY_16, Divide::encode)
}

/// Delivery status (bit 12) and remote IRR (bit 14), which the processor
/// sets in local vector table entries and the kernel never writes (SDM vol.
/// 3A, "Local Vector Table").
const STATUS_BITS: u32 = 1 << 12 | 1 << 14;

/// Whether the register at `offset`, written with `written`, reads back
/// right as `read`: a local vector table entry but for its status bits;
/// the error status register is not compared (it holds the errors seen,
/// which the kernel reports); every other register exactly.
pub fn reads_back(offset: usize, written: u32, read: u32) -> bool {
    match offset {
        local::ERROR_STATUS => true,
        local::LVT_TIMER
        | local::LVT_LINT0
        | local::LVT_LINT1
        | local::LVT_ERROR
        | LVT_CMCI
        | LVT_THERMAL
        | LVT_PERFORMANCE => read & !STATUS_BITS == written,
        _ => read == written,
    }
}

// The local vector table entries the kernel does not otherwise use (SDM
// vol. 3A, "Local APIC Register Address Map" and "Local Vector Table";
// written from memory of the manual, not checked against it here). The
// `bismuth-apic` library does not name them.

/// The corrected-machine-check interrupt entry (CMCI), on processors with
/// seven entries or more.
pub const LVT_CMCI: usize = 0x2F0;
/// The thermal sensor entry, on processors with six entries or more.
pub const LVT_THERMAL: usize = 0x330;
/// The performance-monitoring counters' entry, on processors with five
/// entries or more.
pub const LVT_PERFORMANCE: usize = 0x340;

/// How many of the other entries there can be.
pub const OTHER_ENTRIES: usize = 3;

/// The entries of the local vector table beyond the four every local
/// controller has (timer, LINT0, LINT1, error) that one whose version
/// register reads `version` has, by its count of entries (bits 23:16, the
/// count less one): the performance counters' from five entries (the P6
/// family's), the thermal sensor's from six (the Pentium 4's), the
/// corrected-machine-check entry from seven (from the Nehalem
/// microarchitecture on). In the order the kernel masks them.
pub fn other_entries(version: u32) -> [Option<usize>; OTHER_ENTRIES] {
    let entries = u32::from(bismuth_apic::LocalVersion::read(version).max_lvt_entry) + 1;
    let has = |from: u32, offset: usize| (entries >= from).then_some(offset);
    [
        has(5, LVT_PERFORMANCE),
        has(6, LVT_THERMAL),
        has(7, LVT_CMCI),
    ]
}

/// The mask bit of a local vector table entry, bit 16.
const LVT_MASKED: u32 = 1 << 16;

/// What an entry read as `read` is written with to mask it: the same, with
/// the mask bit set and the status bits, which the processor sets, clear.
/// Its vector and delivery mode stay as the firmware left them: masked,
/// they deliver nothing.
pub fn masked_entry(read: u32) -> u32 {
    (read | LVT_MASKED) & !STATUS_BITS
}

/// The in-service register's eight words, at 100h, 110h, ... 170h, and the
/// interrupt request register's, at 200h to 270h, each holding 32 vectors,
/// vector `n` in bit `n % 32` of word `n / 32` (SDM vol. 3A, "Interrupt,
/// Task, and Processor Priority", the figure "IRR, ISR, and TMR
/// Registers"; from memory).
pub const IN_SERVICE: usize = 0x100;
pub const REQUESTED: usize = 0x200;
/// The distance between two words of either register.
pub const WORD_STRIDE: usize = 0x10;

/// Refuses any vector in service or requested, from the in-service
/// register's words `in_service` and the request register's `requested`:
/// with interrupts turned on, one in service would hold back every vector
/// of its priority class and below until an end of interrupt nobody sends,
/// and one requested would be delivered at once, to a gate that reports it
/// as a fault.
pub fn check_idle(in_service: [u32; 8], requested: [u32; 8]) -> Result<(), InterruptError> {
    if in_service.iter().chain(&requested).all(|&word| word == 0) {
        Ok(())
    } else {
        Err(InterruptError::Pending {
            in_service,
            requested,
        })
    }
}

/// The vectors whose bits `words` sets, lowest first.
pub fn vectors_in(words: [u32; 8]) -> impl Iterator<Item = u8> {
    (0..=255u8).filter(move |&v| {
        words
            .get(usize::from(v / 32))
            .is_some_and(|word| word & 1 << (v % 32) != 0)
    })
}

/// An I/O interrupt controller the MADT lists (type 1, ACPI 6.5, section
/// 5.2.12.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IoController {
    /// Its ID.
    pub id: u8,
    /// The physical address of its registers.
    pub address: u64,
    /// The global system interrupt its first input stands for.
    pub base: u32,
}

/// Every I/O interrupt controller `madt` lists, in table order.
pub fn io_controllers<'a>(madt: &Madt<'a>) -> impl Iterator<Item = IoController> + use<'a> {
    madt.entries().filter_map(|entry| match entry {
        Entry::IoApic {
            id,
            address,
            interrupt_base,
        } => Some(IoController {
            id,
            address: u64::from(address),
            base: interrupt_base,
        }),
        _ => None,
    })
}

/// The bytes of an I/O controller the kernel maps: its select register at
/// 0 and its window at 10h, four bytes each (82093AA data sheet, "Register
/// Description").
pub const IO_BYTES: u64 = 0x14;

/// The inputs an I/O controller whose version register states
/// `max_redirection_entry` has, or why they cannot all be masked: the
/// library indexes inputs 0 to 119 only, the most an 8-bit index reaches.
pub fn io_inputs(address: u64, max_redirection_entry: u8) -> Result<u32, InterruptError> {
    let inputs = u32::from(max_redirection_entry) + 1;
    match bismuth_apic::io::redirection_index(inputs - 1, max_redirection_entry) {
        Ok(_) => Ok(inputs),
        Err(_) => Err(InterruptError::IoInputs {
            address,
            inputs: u64::from(inputs),
        }),
    }
}

/// The writes that mask input `input`, as (index, value): the low half
/// first, with the mask bit, then the high half, so the entry is masked
/// before anything else of it changes. `None` past the inputs
/// [`io_inputs`] accepted.
pub fn io_mask(input: u32, max_redirection_entry: u8) -> Option<[(u32, u32); 2]> {
    let low = bismuth_apic::io::redirection_index(input, max_redirection_entry).ok()?;
    let [masked_low, masked_high] = Redirection::MASKED;
    Some([(low, masked_low), (low + 1, masked_high)])
}

/// Whether a low half read back from a redirection entry is masked (bit
/// 16).
pub fn io_masked(low: u32) -> bool {
    low & Redirection::MASKED[0] != 0
}

/// Why the timer could not be calibrated or did not tick as asked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimerError {
    /// The HPET's base, this address, is zero or not 4 KiB-aligned.
    HpetBase(u64),
    /// The HPET's capabilities register, this value, states a period of
    /// zero or one above 100 ns.
    HpetPeriod(u64),
    /// The HPET's timer of this number still had its interrupt enabled
    /// after it was written disabled.
    HpetTimerOn(u8),
    /// The reference clock did not move over this many reads.
    Stopped(u64),
    /// The reference clock read the same this many times in a row during a
    /// wait, after it had been seen to move.
    StoppedWaiting(u64),
    /// The reference clock went backwards, from the first reading to the
    /// second (for a 32-bit counter, it moved by half its range or more
    /// between two readings microseconds apart).
    Backwards {
        /// The reading before.
        from: u64,
        /// The reading after.
        to: u64,
    },
    /// Counted against each other over the same stretch, the HPET and the
    /// interval timer gave these times, in nanoseconds, further apart than
    /// [`CLOCK_TOLERANCE_PERCENT`] allows, on every attempt.
    Disagree {
        /// The HPET's, the middle of its bracket.
        hpet: u64,
        /// The interval timer's.
        pit: u64,
    },
    /// The HPET comparison's combined bracket, in nanoseconds, is too
    /// wide to establish agreement.
    ClockBracketWide(u64),
    /// The HPET comparison's lower tick bound exceeds its upper bound.
    ClockBracketReversed { low: u64, high: u64 },
    /// A counted wait ended at its bound, this many turns, before its
    /// reference time was up.
    SpinLimit(u64),
    /// The local timer counted down to zero during the calibration.
    RanOut,
    /// The local timer counted nothing during the calibration.
    ZeroCount,
    /// The rate measured, this many Hz, gives no periodic count from 1 to
    /// 2^32 - 1 for the rate asked, or does not fit.
    Rate(u64),
    /// No tick arrived within this many microseconds.
    NoTick(u64),
    /// Only this many of the ticks asked for arrived within the time
    /// allowed.
    MissingTicks(u64),
    /// The ticks took this many microseconds, less than the least, the
    /// second figure, that they can take.
    Early {
        /// Their time, in microseconds.
        elapsed: u64,
        /// The least allowed, in microseconds.
        least: u64,
    },
    /// The time this many ticks take does not fit in 64 bits of
    /// nanoseconds.
    TickCount(u64),
}

/// Checks the HPET's base, `base`, before it is mapped: not zero and on a
/// 4 KiB boundary (the `bismuth-timers` table reader does not check these).
/// A page-aligned base leaves its 400h bytes of registers inside its page,
/// so they cannot wrap past the top of the address range; a base past the
/// processor's physical addresses is refused by the device mapping.
pub fn check_hpet_base(base: u64) -> Result<(), TimerError> {
    if base == 0 || !base.is_multiple_of(4096) {
        return Err(TimerError::HpetBase(base));
    }
    Ok(())
}

/// The HPET's base from its ACPI table `table`, which the ACPI reading
/// kept once the `bismuth-timers` reader accepted it, checked as
/// [`check_hpet_base`] does. A refusal is a table the kernel cannot use,
/// for which it falls back to the interval timer.
pub fn hpet_base(table: &hpet::Description) -> Result<u64, TimerError> {
    check_hpet_base(table.base())?;
    Ok(table.base())
}

/// Tn_INT_ENB_CNF, bit 2 of a timer's configuration register.
const TIMER_ENABLE: u64 = 1 << 2;

/// The value that turns off the interrupt of an HPET timer whose
/// configuration and capability register read `read` (IA-PC HPET 1.0a,
/// section 2.3, "Timer N Configuration and Capability Register",
/// Tn_INT_ENB_CNF, bit 2): the library's `apply` of what was read with only
/// the enable cleared, so every other bit is written back as it was. The
/// library refuses a configuration whose route the timer cannot take, and
/// QEMU's timers reset to one (route 0, which their routes leave out; the
/// route is unused while the interrupt is off); for such a value it is what
/// was read with the enable cleared, which is what `apply` gives whenever
/// it accepts.
pub fn hpet_timer_off(read: u64) -> u64 {
    let mut configuration = hpet::TimerConfiguration::decode(read);
    configuration.enabled = false;
    configuration.apply(read).unwrap_or(read & !TIMER_ENABLE)
}

/// Whether a timer's configuration register, read back, has its interrupt
/// off.
pub fn hpet_timer_is_off(read: u64) -> bool {
    !hpet::TimerConfiguration::decode(read).enabled
}

/// The 64-bit counter's value from reads of its halves in the order high,
/// low, high (the second only if the two highs differ, then low again):
/// when the highs agree the low half was read between them with no carry
/// into the high half; when they differ the low half wrapped, so the
/// second low, read after the second high, belongs with it.
pub fn counter_from_halves(high: u32, low: u32, high_again: u32, low_again: u32) -> u64 {
    if high == high_again {
        u64::from(high) << 32 | u64::from(low)
    } else {
        u64::from(high_again) << 32 | u64::from(low_again)
    }
}

/// How a reference clock's counter moves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Counter {
    /// Up, 64 bits: the HPET with a 64-bit counter.
    Up64,
    /// Up, 32 bits, wrapping at 2^32: an HPET with a 32-bit counter, read
    /// less than 2^32 ticks apart.
    Up32,
    /// Down, 16 bits, wrapping at 2^16: the interval timer's channel 2 in
    /// rate-generator mode with a count of 65536, read less than 65536
    /// ticks (54.9 ms) apart.
    Down16,
}

/// A reference clock's ticks since a first reading, from raw readings of
/// its counter taken close enough together that it cannot have turned
/// over between two of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tally {
    counter: Counter,
    last: u64,
    total: u64,
    /// Readings in a row equal to the one before.
    unchanged: u64,
}

/// How many readings in a row may equal the one before before a wait says
/// the clock has stopped: as many as the first check of the clock makes
/// ([`ADVANCE_READS`]). A clock that ticks at all moves between two
/// readings microseconds apart.
pub const STALL_READS: u64 = ADVANCE_READS;

impl Tally {
    /// Starts at the reading `first`.
    pub fn new(counter: Counter, first: u64) -> Tally {
        Tally {
            counter,
            last: first,
            total: 0,
            unchanged: 0,
        }
    }

    /// Adds the ticks from the last reading to `raw`, and returns the ticks
    /// since the first. Refuses a clock that went backwards: a 64-bit
    /// counter read lower than before (at 100 MHz it turns over after more
    /// than 5,000 years), or a 32-bit one that moved by half its range or
    /// more between two readings (21 s at 100 MHz). The interval timer's
    /// 16-bit count cannot show its direction: any reading is a step down
    /// from the last, modulo 65536. Refuses a clock that read the same
    /// [`STALL_READS`] times in a row.
    pub fn advance(&mut self, raw: u64) -> Result<u64, TimerError> {
        let backwards = TimerError::Backwards {
            from: self.last,
            to: raw,
        };
        let moved = match self.counter {
            Counter::Up64 if raw < self.last => return Err(backwards),
            Counter::Up64 => hpet::elapsed(self.last, raw, true),
            Counter::Up32 => match hpet::elapsed(self.last, raw, false) {
                moved if moved >= 1 << 31 => return Err(backwards),
                moved => moved,
            },
            Counter::Down16 => self.last.wrapping_sub(raw) & 0xFFFF,
        };
        if moved == 0 {
            self.unchanged = self.unchanged.saturating_add(1);
            if self.unchanged >= STALL_READS {
                return Err(TimerError::StoppedWaiting(self.unchanged));
            }
        } else {
            self.unchanged = 0;
        }
        self.last = raw;
        self.total = self.total.saturating_add(moved);
        Ok(self.total)
    }
}

/// Waits, a counted loop of at most `turns` turns, until `done` gives a
/// value or the clock read by `read`, counted on `tally`, has gone `limit`
/// ticks; `pause` runs between turns. Returns the ticks by then and what
/// `done` gave, the value it saw, if it gave one. The clock is read before
/// `done` is asked on each turn, so the ticks returned are no later than
/// the moment `done` saw its value.
pub fn wait<T>(
    tally: &mut Tally,
    limit: u64,
    turns: u64,
    mut read: impl FnMut() -> u64,
    mut done: impl FnMut() -> Option<T>,
    mut pause: impl FnMut(),
) -> Result<(u64, Option<T>), TimerError> {
    for _ in 0..turns {
        let now = tally.advance(read())?;
        if let Some(seen) = done() {
            return Ok((now, Some(seen)));
        }
        if now >= limit {
            return Ok((now, None));
        }
        pause();
    }
    Err(TimerError::SpinLimit(turns))
}

/// With the periodic timer started and interrupts on: waits for the first
/// tick for at most [`FIRST_TICK_WAIT_NS`] of the clock read by `read` (of
/// rate `rate`, moving as `counter` says), then for [`TICKS`] more for at
/// most [`TICKS_WAIT_NS`], each a counted wait of at most its
/// [`turn_limit`] turns, with `ticks` giving the ticks counted so far. Returns the ticks
/// counted from the first, and their time in nanoseconds: each count is the
/// one the wait's condition saw, never read again after it, so a tick that
/// lands just after cannot add an eleventh or move the start.
pub fn count_ticks(
    rate: Rate,
    counter: Counter,
    mut read: impl FnMut() -> u64,
    mut ticks: impl FnMut() -> u64,
    mut pause: impl FnMut(),
) -> Result<(u64, u64), TimerError> {
    let to_ticks = |ns: u64| rate.to_ticks(ns, Rounding::Up).unwrap_or(u64::MAX);
    let mut tally = Tally::new(counter, read());
    let before = ticks();
    let (first_at, first) = wait(
        &mut tally,
        to_ticks(FIRST_TICK_WAIT_NS),
        turn_limit(FIRST_TICK_WAIT_NS),
        &mut read,
        || Some(ticks()).filter(|&now| now > before),
        &mut pause,
    )?;
    let Some(first) = first else {
        return Err(TimerError::NoTick(FIRST_TICK_WAIT_NS / 1000));
    };
    let want = first.saturating_add(TICKS);
    let mut last = first;
    let (last_at, came) = wait(
        &mut tally,
        first_at.saturating_add(to_ticks(TICKS_WAIT_NS)),
        turn_limit(TICKS_WAIT_NS),
        &mut read,
        || {
            last = ticks();
            Some(last).filter(|&now| now >= want)
        },
        &mut pause,
    )?;
    let Some(seen) = came else {
        return Err(TimerError::MissingTicks(last.saturating_sub(first)));
    };
    let elapsed = rate
        .to_nanoseconds(last_at.saturating_sub(first_at), Rounding::Nearest)
        .unwrap_or(u64::MAX);
    Ok((seen.saturating_sub(first), elapsed))
}

/// How long the local timer is counted against the reference clock: 10 ms.
pub const CALIBRATION_NS: u64 = 10_000_000;
/// The local timer's count during the calibration: the most a 32-bit
/// count holds, so it cannot run out unless its clock is above 429 GHz
/// (SDM vol. 3A, "APIC Timer": the initial and current count registers are
/// 32 bits).
pub const CALIBRATION_COUNT: u32 = u32::MAX;

/// The reference clock's ticks in [`CALIBRATION_NS`], rounded up so the
/// stretch is never shorter than asked.
pub fn calibration_ticks(reference: Rate) -> Result<u64, TimerError> {
    reference
        .to_ticks(CALIBRATION_NS, Rounding::Up)
        .map_err(|_| TimerError::Rate(0))
}

/// The local timer's rate, in Hz, from its current count `current` after
/// it started at [`CALIBRATION_COUNT`] and the reference clock, of rate
/// `reference`, counted `reference_ticks` meanwhile: the library's exact
/// arithmetic, rounded to the nearest. A count of zero is refused, and so
/// is a timer that ran out.
pub fn calibrated_rate(
    current: u32,
    reference_ticks: u64,
    reference: Rate,
) -> Result<u64, TimerError> {
    if current == 0 {
        return Err(TimerError::RanOut);
    }
    let counted = u64::from(CALIBRATION_COUNT - current);
    if counted == 0 {
        return Err(TimerError::ZeroCount);
    }
    match bismuth_timers::frequency(counted, reference_ticks, reference) {
        Ok(0) => Err(TimerError::ZeroCount),
        Ok(rate) => Ok(rate),
        Err(_) => Err(TimerError::Rate(0)),
    }
}

/// The reference clock's ticks between the middles of two bracketing pairs
/// of readings: the start bracketed by readings 0 and `start_after`, the
/// end by `end_before` and `end_after`, all counted from the first. Taking
/// the middles halves the error a delay between a reading and the local
/// timer's access next to it would make, whichever side it falls on.
pub fn between_middles(start_after: u64, end_before: u64, end_after: u64) -> u64 {
    end_before
        .saturating_add(end_after)
        .saturating_sub(start_after)
        / 2
}

/// The most measurements the calibration takes: 5, at 10 ms each.
pub const MEASUREMENTS: usize = 5;
/// How far apart two measurements may be and still agree, in parts per
/// ten thousand of the lower: 0.5%, as much as a bracket at
/// [`WIDEST_BRACKET_NS`] can move one. Under QEMU on a loaded host two
/// measurements of one boot with narrow brackets came within 0.27% of
/// each other, while a stall inside a bracket moved one by 0.3% to 190%
/// (`docs/kernel.md`, "Calibrating the timer").
pub const AGREE_PER_10000: u64 = 50;
/// The widest the two brackets of a measurement may be together, in
/// nanoseconds of the reference: 100 µs. The middles put the error a
/// bracket can make at half its width, so at most 0.5% of the 10 ms. Under
/// QEMU on a loaded host they were mostly about 23 µs with the HPET
/// (15 µs at the least) and about 60 µs with the interval timer; past
/// 100 µs on about one measurement in seventy-five after the first, each
/// 0.5% to 1.2% off, and always on the first, 0.19 to 0.59 ms; and a
/// millisecond or more with a host stall inside one.
pub const WIDEST_BRACKET_NS: u64 = 100_000;

/// One measurement of the local timer: its rate, in Hz, and how wide its
/// two brackets were together, in nanoseconds of the reference.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Measurement {
    pub rate: u64,
    pub bracket: u64,
}

/// One measurement from its readings, as [`calibrated_rate`] and
/// [`between_middles`] take them: the start bracketed by readings 0 and
/// `start_after`, the end by `end_before` and `end_after`, of a reference of
/// rate `reference`; the brackets' width is `start_after` plus
/// `end_after - end_before`, rounded up to nanoseconds.
pub fn measurement(
    current: u32,
    start_after: u64,
    end_before: u64,
    end_after: u64,
    reference: Rate,
) -> Result<Measurement, TimerError> {
    let ticks = between_middles(start_after, end_before, end_after);
    let rate = calibrated_rate(current, ticks, reference)?;
    let width = start_after.saturating_add(end_after.saturating_sub(end_before));
    let bracket = reference
        .to_nanoseconds(width, Rounding::Up)
        .unwrap_or(u64::MAX);
    Ok(Measurement { rate, bracket })
}

/// What the calibration settled on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Calibration {
    /// The rate reported, in Hz.
    pub rate: u64,
    /// How many measurements were taken.
    pub measured: u64,
    /// How many of them were set aside for a bracket wider than
    /// [`WIDEST_BRACKET_NS`].
    pub wide: u64,
    /// Whether two measurements agreed: if not, the rate is the median.
    pub agreed: bool,
}

/// Whether the rates `a` and `b` agree within [`AGREE_PER_10000`].
pub fn agree(a: u64, b: u64) -> bool {
    let (low, high) = (a.min(b), a.max(b));
    u128::from(high - low) * 10_000 <= u128::from(low) * u128::from(AGREE_PER_10000)
}

/// What the calibration reports from the first [`MEASUREMENTS`] of
/// `measurements`, oldest first: those with a bracket wider than
/// [`WIDEST_BRACKET_NS`] set aside; of the rest, the first two to agree,
/// taking the measurements in order and each against those before it,
/// give their mean, rounded down, and `agreed`. If no two agree, the
/// median of the rest (the mean of the two middle ones, rounded down, when
/// there is an even number), or of all of them when every one was set
/// aside. `None` when there are none. The kernel takes measurements until
/// this agrees or there are [`MEASUREMENTS`].
pub fn settle(measurements: &[Measurement]) -> Option<Calibration> {
    let taken = &measurements[..measurements.len().min(MEASUREMENTS)];
    let narrow = |m: &&Measurement| m.bracket <= WIDEST_BRACKET_NS;
    let mean = |a: u64, b: u64| a / 2 + b / 2 + (a % 2 + b % 2) / 2;
    let wide = taken.len() - taken.iter().filter(narrow).count();
    let calibration = |rate, agreed| Calibration {
        rate,
        measured: taken.len() as u64,
        wide: wide as u64,
        agreed,
    };
    for (later, b) in taken.iter().enumerate().filter(|(_, m)| narrow(m)) {
        if let Some(a) = taken[..later]
            .iter()
            .filter(narrow)
            .find(|a| agree(a.rate, b.rate))
        {
            return Some(calibration(mean(a.rate, b.rate), true));
        }
    }
    let every = wide == taken.len();
    let mut rates = [0; MEASUREMENTS];
    let mut count = 0;
    for (slot, m) in rates
        .iter_mut()
        .zip(taken.iter().filter(|m| every || narrow(m)))
    {
        *slot = m.rate;
        count += 1;
    }
    let rates = rates.get_mut(..count)?;
    // An insertion sort: at most five, and far smaller in the kernel file
    // than the library's sort.
    for unsorted in 1..rates.len() {
        let mut at = unsorted;
        while at > 0 && rates[at - 1] > rates[at] {
            rates.swap(at - 1, at);
            at -= 1;
        }
    }
    let middle = |at: usize| rates.get(at).copied();
    let median = if count % 2 == 1 {
        middle(count / 2)?
    } else {
        mean(middle(count.checked_sub(2)? / 2)?, middle(count / 2)?)
    };
    Some(calibration(median, false))
}

/// The rate the periodic timer is asked for: 100 Hz.
pub const ASKED_HZ: u64 = 100;
/// The ticks the kernel lets arrive: 10, so 100 ms at [`ASKED_HZ`].
pub const TICKS: u64 = 10;

/// The periodic initial count for `asked` Hz on a timer that counts `rate`
/// Hz: `rate / asked`, rounded to the nearest with halves up, from 1 to
/// 2^32 - 1. A zero request uses 1 Hz.
pub fn periodic_count(rate: u64, asked: u64) -> Result<u32, TimerError> {
    let asked = asked.max(1);
    // Compare the remainder with half the divisor without doubling it.
    // If the quotient is u64::MAX the divisor is 1 and the remainder is 0.
    let count = rate / asked + u64::from(rate % asked >= asked.div_ceil(2));
    match u32::try_from(count) {
        Ok(count) if count > 0 => Ok(count),
        _ => Err(TimerError::Rate(rate)),
    }
}

/// The least time the ticks may take, in percent of `ticks` periods of
/// `asked` Hz: 70%. Ticks are never early by the timer's own count, so
/// taking clearly less than their time means the calibration or the count
/// is wrong: a timer running twice as fast as asked takes at most half.
/// Ticks are often late, and the first one seen being late shortens the
/// time from it to the tenth after it (the later ones keep to the timer's
/// own schedule), so 30% is left for that: three periods. There is no
/// most: under QEMU without acceleration the ticks arrive when the host
/// gets round to them, so their lateness measures the host, not the kernel
/// (`docs/kernel.md`, "Calibrating the timer").
pub const LEAST_PERCENT: u64 = 70;

/// The elapsed time, in nanoseconds, that `ticks` periods of `asked` Hz take
/// exactly, and the least [`LEAST_PERCENT`] allows; refused if it does not
/// fit in 64 bits.
pub fn elapsed_bounds(ticks: u64, asked: u64) -> Result<(u64, u64), TimerError> {
    let exact = Rate::hz(asked.max(1))
        .and_then(|rate| rate.to_nanoseconds(ticks, Rounding::Down))
        .map_err(|_| TimerError::TickCount(ticks))?;
    // Scale the whole hundreds and their remainder separately so the
    // product fits even when `exact` is u64::MAX.
    let least = exact / 100 * LEAST_PERCENT + exact % 100 * LEAST_PERCENT / 100;
    Ok((exact, least))
}

/// Checks the time the ticks took, `elapsed` nanoseconds, against the least
/// of [`elapsed_bounds`]. Late ticks are not refused.
pub fn check_elapsed(ticks: u64, asked: u64, elapsed: u64) -> Result<(), TimerError> {
    let (_, least) = elapsed_bounds(ticks, asked)?;
    if elapsed >= least {
        Ok(())
    } else {
        Err(TimerError::Early {
            elapsed: elapsed / 1000,
            least: least / 1000,
        })
    }
}

/// How long the kernel waits for the first tick, by the reference clock:
/// 2 s, 200 periods at [`ASKED_HZ`]. Long enough that a busy host cannot
/// end it (the first tick has come within one period plus some 16 ms on
/// every run seen), short enough that a timer that never fires is reported
/// within seconds.
pub const FIRST_TICK_WAIT_NS: u64 = 2_000_000_000;

/// How long the kernel waits for the ticks after the first: 5 s, fifty
/// times their 100 ms. A loaded host has been seen to stretch them to
/// 170 ms.
pub const TICKS_WAIT_NS: u64 = 5_000_000_000;

/// The least time a turn of a counted wait is taken to last: 50 ns. Each
/// turn reads the reference clock at least once, and under QEMU without
/// acceleration on an idle host that takes about 3.6 microseconds for the
/// HPET and 1.0 to 1.2 for the interval timer (more on a busy host); a
/// device read on real hardware takes some hundreds of nanoseconds.
pub const LEAST_TURN_NS: u64 = 50;

/// The most turns a counted wait of `ns` nanoseconds of reference time
/// takes, whatever the clock says: the wait's time over [`LEAST_TURN_NS`],
/// so a clock that keeps time never meets it. It is the backstop for a
/// clock that creeps, moving too seldom to be seen as stopped
/// ([`STALL_READS`]) yet too slowly for the wait's time to come: 200,000
/// turns for the 10 ms calibration, under a second under QEMU; 40,000,000
/// for the first tick's 2 s and 100,000,000 for the ticks' 5 s, minutes
/// under QEMU (`docs/kernel.md`, "Every wait is bounded", for the figures
/// measured). A clock that stops ends at [`STALL_READS`] instead.
pub fn turn_limit(ns: u64) -> u64 {
    (ns / LEAST_TURN_NS).max(1)
}

/// How many reads the kernel makes of a reference clock, waiting for it to
/// move at all, before it says the clock does not work.
pub const ADVANCE_READS: u64 = 100_000;

/// The reference clock used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Clock {
    /// The HPET at this physical address.
    Hpet(u64),
    /// The legacy interval timer's channel 2.
    Pit,
}

impl Clock {
    fn name(self) -> &'static str {
        match self {
            Clock::Hpet(_) => "hpet",
            Clock::Pit => "pit",
        }
    }
}

/// How long the HPET and the interval timer are counted against each
/// other: 10 ms of the HPET.
pub const CHECK_NS: u64 = 10_000_000;
/// How far outside the HPET's bracket the interval timer's time may be,
/// in percent of the bracket's ends: 1%. QEMU emulates both from the same
/// clock: on an idle host the interval timer's time came within 0.1% of
/// the middle of the HPET's bracket, and on a loaded one, where a stall
/// widens the bracket (its middle was up to 6.6% from the interval
/// timer's time), they agreed on the first attempt on every boot seen
/// (`docs/kernel.md`, "Calibrating the timer"). A period misstated by a
/// factor of two is 100% out.
pub const CLOCK_TOLERANCE_PERCENT: u64 = 1;
/// How many times the comparison is made before its last error is
/// returned: a host stall can widen a bracket or lose a turn of the
/// interval timer's 16-bit count (54.9 ms between readings). Each attempt
/// must have a bracket no wider than [`WIDEST_BRACKET_NS`]. This limits
/// uncertainty, not clock error to strictly 1%.
pub const CHECK_ATTEMPTS: u64 = 3;

/// The HPET's and the interval timer's times over the same stretch, in
/// nanoseconds, and the attempt they agreed on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClockCheck {
    /// Which attempt, from 1.
    pub attempt: u64,
    /// The HPET's time: the middle of the bracket below.
    pub hpet: u64,
    /// The interval timer's.
    pub pit: u64,
}

/// Compares the two clocks over one stretch: the interval timer counted
/// `pit_ticks` between two of its readings, and the HPET, of stated rate
/// `hpet`, read just before and just after each of those readings, counted
/// at least `low` and at most `high` ticks between them. They agree if
/// the interval timer's time lies within the HPET's bracket widened by
/// [`CLOCK_TOLERANCE_PERCENT`] either way, so a delay between the
/// readings widens the bracket rather than making a disagreement. The
/// result gives the middle of the bracket as the HPET's time. Reversed
/// bounds, conversions that do not fit and a combined bracket wider than
/// [`WIDEST_BRACKET_NS`] are refused before checking agreement.
pub fn check_clocks(
    hpet: Rate,
    low: u64,
    high: u64,
    pit_ticks: u64,
    attempt: u64,
) -> Result<ClockCheck, TimerError> {
    let width = high
        .checked_sub(low)
        .ok_or(TimerError::ClockBracketReversed { low, high })?;
    let ns = |rate: Rate, ticks: u64, rounding| {
        rate.to_nanoseconds(ticks, rounding)
            .map_err(|_| TimerError::TickCount(ticks))
    };
    let bracket = ns(hpet, width, Rounding::Up)?;
    if bracket > WIDEST_BRACKET_NS {
        return Err(TimerError::ClockBracketWide(bracket));
    }
    let least = ns(hpet, low, Rounding::Down)?;
    let most = ns(hpet, high, Rounding::Up)?;
    let pit = ns(bismuth_timers::pit::RATE, pit_ticks, Rounding::Nearest)?;
    let middle = least / 2 + most / 2;
    let percent = u128::from(CLOCK_TOLERANCE_PERCENT);
    let agree = u128::from(pit) * 100 >= u128::from(least) * (100 - percent)
        && u128::from(pit) * 100 <= u128::from(most) * (100 + percent);
    if agree {
        Ok(ClockCheck {
            attempt,
            hpet: middle,
            pit,
        })
    } else {
        Err(TimerError::Disagree { hpet: middle, pit })
    }
}

/// What the clock line says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClockReport {
    /// The clock used.
    pub clock: Clock,
    /// The HPET's period, in femtoseconds, or 0.
    pub period: u32,
    /// Its counter's width.
    pub bits: u32,
    /// Whether the kernel started the HPET's counter.
    pub started: bool,
    /// How many timers the HPET has, each with its interrupt turned off.
    pub timers: u8,
    /// The comparison with the interval timer, or `None` when there is
    /// nothing to compare with: the interval timer itself, or an HPET on a
    /// machine whose interval timer did not move.
    pub check: Option<ClockCheck>,
}

/// `BISMUTH KERNEL PIC base=<vector> masks=<primary>,<secondary>` once the
/// legacy controllers are moved and masked, or `BISMUTH KERNEL PIC none`
/// when the MADT says there are none.
pub fn pic_line(masks: Option<(u8, u8)>) -> Line {
    let mut line = Line::new("BISMUTH KERNEL PIC ");
    match masks {
        Some((primary, secondary)) => {
            line.push("base=")
                .push_hex(u64::from(LEGACY_BASE))
                .push(" masks=")
                .push_hex(u64::from(primary))
                .push(",")
                .push_hex(u64::from(secondary));
        }
        None => {
            line.push("none");
        }
    }
    line
}

/// What the local controller reads once it is set up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalReport {
    /// Its local APIC ID.
    pub id: u8,
    /// `IA32_APIC_BASE` as read.
    pub msr: u64,
    /// The spurious-interrupt register, the timer, LINT0, LINT1 and error
    /// entries, and the error status, as read back.
    pub spurious: u32,
    pub timer: u32,
    pub lint0: u32,
    pub lint1: u32,
    pub error: u32,
    pub status: u32,
    /// How many of the other local vector table entries
    /// ([`other_entries`]) the controller has, each masked and read back
    /// masked.
    pub others: u32,
    /// How many times the spurious vector's handler ran for the kernel's
    /// own `int 255`.
    pub returned: u64,
}

/// `BISMUTH KERNEL LAPIC id=<n> msr=<value> spurious=<value> timer=<value>
/// lint0=<value> lint1=<value> error=<value> esr=<value> others=<n>
/// returned=<n>`.
pub fn local_line(report: &LocalReport) -> Line {
    let mut line = Line::new("BISMUTH KERNEL LAPIC id=");
    line.push_decimal(u64::from(report.id))
        .push(" msr=")
        .push_hex(report.msr)
        .push(" spurious=")
        .push_hex(u64::from(report.spurious))
        .push(" timer=")
        .push_hex(u64::from(report.timer))
        .push(" lint0=")
        .push_hex(u64::from(report.lint0))
        .push(" lint1=")
        .push_hex(u64::from(report.lint1))
        .push(" error=")
        .push_hex(u64::from(report.error))
        .push(" esr=")
        .push_hex(u64::from(report.status))
        .push(" others=")
        .push_decimal(u64::from(report.others))
        .push(" returned=")
        .push_decimal(report.returned);
    line
}

/// `BISMUTH KERNEL IOAPIC id=<n> at=<address> gsi=<n> version=<value>
/// inputs=<n> masked=<n>`: one I/O controller, its version register's
/// version, its inputs, and how many read back masked.
pub fn io_line(controller: &IoController, version: u8, inputs: u32, masked: u32) -> Line {
    let mut line = Line::new("BISMUTH KERNEL IOAPIC id=");
    line.push_decimal(u64::from(controller.id))
        .push(" at=")
        .push_hex(controller.address)
        .push(" gsi=")
        .push_decimal(u64::from(controller.base))
        .push(" version=")
        .push_hex(u64::from(version))
        .push(" inputs=")
        .push_decimal(u64::from(inputs))
        .push(" masked=")
        .push_decimal(u64::from(masked));
    line
}

/// `BISMUTH KERNEL CLOCK hpet at=<address> period=<fs> bits=<32 or 64>
/// started=<0 or 1> timers=<n> checked=<attempt> hpet=<ns>ns pit=<ns>ns`,
/// or `BISMUTH KERNEL CLOCK pit channel=2 checked=0`: the reference clock;
/// for the HPET whether the kernel had to start its counter and how many
/// timers it turned off; and the attempt on which the HPET and the interval
/// timer agreed, with their times, or `checked=0` when there was nothing
/// to check against.
pub fn clock_line(report: &ClockReport) -> Line {
    let mut line = Line::new("BISMUTH KERNEL CLOCK ");
    line.push(report.clock.name());
    match report.clock {
        Clock::Hpet(at) => {
            line.push(" at=")
                .push_hex(at)
                .push(" period=")
                .push_decimal(u64::from(report.period))
                .push(" bits=")
                .push_decimal(u64::from(report.bits))
                .push(" started=")
                .push(if report.started { "1" } else { "0" })
                .push(" timers=")
                .push_decimal(u64::from(report.timers));
        }
        Clock::Pit => {
            line.push(" channel=2");
        }
    }
    match report.check {
        Some(check) => {
            line.push(" checked=")
                .push_decimal(check.attempt)
                .push(" hpet=")
                .push_decimal(check.hpet)
                .push("ns pit=")
                .push_decimal(check.pit)
                .push("ns");
        }
        None => {
            line.push(" checked=0");
        }
    }
    line
}

/// The start of the line that says the kernel uses the interval timer
/// though an HPET table was listed.
const FALLBACK: &str = "BISMUTH KERNEL CLOCK FALLBACK to the interval timer: ";

/// `BISMUTH KERNEL CLOCK FALLBACK to the interval timer: ` and why the
/// HPET table the reading kept cannot be used (its base).
pub fn fallback_line(error: TimerError) -> Line {
    let mut line = Line::new(FALLBACK);
    push_timer_reason(&mut line, error);
    line
}

/// The same line when the HPET tables listed were all refused while the
/// ACPI tables were read, with the last one's reason as the ACPI lines
/// word it (`acpi::Optional::Refused`). Its reason is not a [`TimerError`],
/// so that error stays as small as it was: it is the error type of every
/// step of the calibration.
pub fn refused_hpet_line(error: &crate::acpi::AcpiError) -> Line {
    let mut line = Line::new(FALLBACK);
    crate::acpi::push_reason(&mut line, error);
    line
}

/// What the timer did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimerReport {
    /// The reference clock.
    pub clock: Clock,
    /// The local timer's measured rate, in Hz, after the divisor, and how
    /// it was settled on.
    pub calibration: Calibration,
    /// The periodic initial count.
    pub count: u32,
    /// The ticks counted.
    pub ticks: u64,
    /// How long they took by the reference clock, in nanoseconds.
    pub elapsed: u64,
    /// How deep the stack went from before the calibration to after the
    /// ticks, interrupts included, in bytes below its top.
    pub stack: u64,
}

/// `BISMUTH KERNEL TIMER clock=<name> lapic=<Hz> measured=<n> wide=<n>
/// agreed=<0 or 1> divide=16 asked=<Hz> count=<n> ticks=<n>
/// elapsed=<us>us stack=<bytes>`.
pub fn timer_line(report: &TimerReport) -> Line {
    let calibration = &report.calibration;
    let mut line = Line::new("BISMUTH KERNEL TIMER clock=");
    line.push(report.clock.name())
        .push(" lapic=")
        .push_decimal(calibration.rate)
        .push(" measured=")
        .push_decimal(calibration.measured)
        .push(" wide=")
        .push_decimal(calibration.wide)
        .push(" agreed=")
        .push(if calibration.agreed { "1" } else { "0" })
        .push(" divide=")
        .push_decimal(u64::from(DIVISOR))
        .push(" asked=")
        .push_decimal(ASKED_HZ)
        .push(" count=")
        .push_decimal(u64::from(report.count))
        .push(" ticks=")
        .push_decimal(report.ticks)
        .push(" elapsed=")
        .push_decimal(report.elapsed / 1000)
        .push("us stack=")
        .push_decimal(report.stack);
    line
}

/// `BISMUTH KERNEL INTERRUPTS ERROR: ` and what went wrong.
pub fn interrupt_error_line(error: InterruptError) -> Line {
    let mut line = Line::new("BISMUTH KERNEL INTERRUPTS ERROR: ");
    match error {
        InterruptError::NoLocalApic => {
            line.push("the processor has no local interrupt controller");
        }
        InterruptError::Disabled(msr) => {
            line.push("the local interrupt controller is disabled: IA32_APIC_BASE=")
                .push_hex(msr);
        }
        InterruptError::X2Apic(msr) => {
            line.push("the local interrupt controller is in x2APIC mode: IA32_APIC_BASE=")
                .push_hex(msr);
        }
        InterruptError::Elsewhere { msr, tables } => {
            line.push("the local interrupt controller is at ")
                .push_hex(msr)
                .push(", the ACPI tables say ")
                .push_hex(tables);
        }
        InterruptError::NmiInput(lint) => {
            line.push("an NMI entry names local input ")
                .push_decimal(u64::from(lint));
        }
        InterruptError::NmiFlags => {
            line.push("an NMI entry has reserved flags");
        }
        InterruptError::ReadBack { offset, read } => {
            line.push("the local register at ")
                .push_hex(offset)
                .push(" read back ")
                .push_hex(u64::from(read));
        }
        InterruptError::LegacyMasks(primary, secondary) => {
            line.push("the legacy controllers' masks read back ")
                .push_hex(u64::from(primary))
                .push(",")
                .push_hex(u64::from(secondary));
        }
        InterruptError::ReturnPath => {
            line.push("int 255 did not return as it must");
        }
        InterruptError::ReturnPathTick => {
            line.push("a timer tick did not return as it must");
        }
        InterruptError::Pending {
            in_service,
            requested,
        } => {
            line.push("before interrupts are on: in-service=");
            push_vectors(&mut line, in_service);
            line.push(" requested=");
            push_vectors(&mut line, requested);
        }
        InterruptError::IoInputs { address, inputs } => {
            line.push("the I/O interrupt controller at ")
                .push_hex(address)
                .push(" states more inputs than 120: ")
                .push_decimal(inputs);
        }
        InterruptError::IoNotMasked { address, input } => {
            line.push("the I/O interrupt controller at ")
                .push_hex(address)
                .push(" did not mask input ")
                .push_decimal(input);
        }
    }
    line
}

/// The most vectors [`push_vectors`] names.
const VECTORS_NAMED: usize = 6;

/// The vectors `words` sets, in decimal, comma-separated, the first
/// [`VECTORS_NAMED`] and then `,...` if there are more; `none` if none.
fn push_vectors(line: &mut Line, words: [u32; 8]) {
    let mut vectors = vectors_in(words);
    match vectors.next() {
        None => {
            line.push("none");
        }
        Some(first) => {
            line.push_decimal(u64::from(first));
            for (named, vector) in (1..).zip(vectors) {
                if named == VECTORS_NAMED {
                    line.push(",...");
                    break;
                }
                line.push(",").push_decimal(u64::from(vector));
            }
        }
    }
}

/// `BISMUTH KERNEL TIMER ERROR: ` and what went wrong.
pub fn timer_error_line(error: TimerError) -> Line {
    let mut line = Line::new("BISMUTH KERNEL TIMER ERROR: ");
    push_timer_reason(&mut line, error);
    line
}

/// What went wrong with the clock or the timer, in words.
pub fn push_timer_reason(line: &mut Line, error: TimerError) {
    match error {
        TimerError::HpetBase(base) => {
            line.push("the HPET's base is zero or unaligned: ")
                .push_hex(base);
        }
        TimerError::HpetTimerOn(timer) => {
            line.push("the HPET's timer ")
                .push_decimal(u64::from(timer))
                .push(" kept its interrupt on");
        }
        TimerError::StoppedWaiting(reads) => {
            line.push("the reference clock stopped: it read the same ")
                .push_decimal(reads)
                .push(" times in a row");
        }
        TimerError::Backwards { from, to } => {
            line.push("the reference clock went backwards: from ")
                .push_hex(from)
                .push(" to ")
                .push_hex(to);
        }
        TimerError::Disagree { hpet, pit } => {
            line.push("the HPET and the interval timer disagree: hpet=")
                .push_decimal(hpet)
                .push("ns pit=")
                .push_decimal(pit)
                .push("ns over the same stretch");
        }
        TimerError::ClockBracketWide(width) => {
            line.push("the HPET comparison is inconclusive: bracket=")
                .push_decimal(width)
                .push("ns exceeds ")
                .push_decimal(WIDEST_BRACKET_NS)
                .push("ns");
        }
        TimerError::ClockBracketReversed { low, high } => {
            line.push("the HPET comparison bounds are reversed: low=")
                .push_decimal(low)
                .push(" high=")
                .push_decimal(high)
                .push(" ticks");
        }
        TimerError::TickCount(ticks) => {
            line.push("no time for ")
                .push_decimal(ticks)
                .push(" ticks fits in 64 bits");
        }
        TimerError::HpetPeriod(capabilities) => {
            line.push("the HPET's period is zero or above 100 ns: capabilities=")
                .push_hex(capabilities);
        }
        TimerError::Stopped(reads) => {
            line.push("the reference clock did not move in ")
                .push_decimal(reads)
                .push(" reads");
        }
        TimerError::SpinLimit(turns) => {
            line.push("a wait reached its bound of ")
                .push_decimal(turns)
                .push(" turns");
        }
        TimerError::RanOut => {
            line.push("the local timer ran out during the calibration");
        }
        TimerError::ZeroCount => {
            line.push("the calibration counted no local timer ticks");
        }
        TimerError::Rate(rate) => {
            line.push("no periodic count for the measured rate: ")
                .push_decimal(rate)
                .push(" Hz");
        }
        TimerError::NoTick(waited) => {
            line.push("no tick within ")
                .push_decimal(waited)
                .push(" us");
        }
        TimerError::MissingTicks(ticks) => {
            line.push("only ")
                .push_decimal(ticks)
                .push(" ticks arrived in the time allowed");
        }
        TimerError::Early { elapsed, least } => {
            line.push("the ticks took ")
                .push_decimal(elapsed)
                .push(" us, less than the least ")
                .push_decimal(least)
                .push(" us");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bismuth_acpi::{Polarity, Trigger};

    /// A MADT of `entries`, with the header's length and checksum right.
    fn madt(entries: &[&[u8]]) -> Vec<u8> {
        let mut table = vec![0u8; 44];
        table[..4].copy_from_slice(b"APIC");
        table[8] = 3;
        table[36..40].copy_from_slice(&0xFEE0_0000u32.to_le_bytes());
        table[40] = 1;
        for entry in entries {
            table.extend_from_slice(entry);
        }
        let length = table.len() as u32;
        table[4..8].copy_from_slice(&length.to_le_bytes());
        let sum = table.iter().fold(0u8, |sum, b| sum.wrapping_add(*b));
        table[9] = 0u8.wrapping_sub(sum);
        table
    }

    fn local_apic(uid: u8, id: u8) -> [u8; 8] {
        [0, 8, uid, id, 1, 0, 0, 0]
    }

    fn nmi(uid: u8, flags: u16, lint: u8) -> [u8; 6] {
        let [low, high] = flags.to_le_bytes();
        [4, 6, uid, low, high, lint]
    }

    fn io_apic(id: u8, address: u32, base: u32) -> Vec<u8> {
        let mut entry = vec![1, 12, id, 0];
        entry.extend_from_slice(&address.to_le_bytes());
        entry.extend_from_slice(&base.to_le_bytes());
        entry
    }

    #[test]
    fn the_vector_table_gives_each_vector_one_owner() {
        let owners: Vec<_> = (0..=255u8).map(owner).collect();
        assert!(owners[..32].iter().all(|&o| o == Owner::Exception));
        assert!(owners[32..48].iter().all(|&o| o == Owner::Legacy));
        assert_eq!(owners[48], Owner::Timer);
        assert_eq!(owners[49], Owner::LocalError);
        assert!(owners[50..255].iter().all(|&o| o == Owner::Unassigned));
        assert_eq!(owners[255], Owner::Spurious);
        // Only these two return (`vectors::stub` gives them the returning
        // path); every other vector keeps the stub that reports and stops.
        let returning: Vec<u8> = (0..=255u8)
            .filter(|&v| matches!(owner(v), Owner::Timer | Owner::Spurious))
            .collect();
        assert_eq!(returning, [TIMER_VECTOR, SPURIOUS_VECTOR]);
        // The library takes every vector the kernel gives out, and the
        // legacy base it moves the 8259s to.
        assert!(Vector::new(TIMER_VECTOR).is_ok());
        assert!(Vector::new(ERROR_VECTOR).is_ok());
        assert_eq!(SPURIOUS_VECTOR, Vector::SPURIOUS.number());
        assert_eq!(SPURIOUS_VECTOR & 0xF, 0xF);
        assert!(bismuth_apic::legacy::setup(LEGACY_BASE).is_ok());
        // No vector that returns is one whose exception pushes an error
        // code, which would shift the frame by eight bytes.
        assert!(returning.iter().all(|&v| v >= 32));
    }

    #[test]
    fn the_apic_base_must_be_enabled_xapic_and_where_the_tables_say() {
        let qemu = 0xFEE0_0900;
        assert_eq!(check_apic_base(qemu, 0xFEE0_0000), Ok(true));
        assert_eq!(check_apic_base(0xFEE0_0800, 0xFEE0_0000), Ok(false));
        assert_eq!(
            check_apic_base(0xFEE0_0100, 0xFEE0_0000),
            Err(InterruptError::Disabled(0xFEE0_0100))
        );
        assert_eq!(
            check_apic_base(0xFEE0_0D00, 0xFEE0_0000),
            Err(InterruptError::X2Apic(0xFEE0_0D00))
        );
        assert_eq!(
            check_apic_base(0xFEE0_0900, 0xFEC0_0000),
            Err(InterruptError::Elsewhere {
                msr: 0xFEE0_0000,
                tables: 0xFEC0_0000
            })
        );
        // A base above 4 GiB, as an override entry can give.
        assert_eq!(
            check_apic_base(0x12_3456_7000 | 0x800, 0x12_3456_7000),
            Ok(false)
        );
        assert_eq!(apic_id(0x0300_0000), 3);
    }

    #[test]
    fn the_nmi_entries_that_apply_set_the_lint_inputs() {
        // QEMU's: every processor, conforming flags, LINT1.
        let table = madt(&[&local_apic(0, 0), &nmi(0xFF, 0, 1)]);
        let table = Madt::read(&table).expect("madt");
        let [lint0, lint1] = lint_entries(&table, 0).expect("lints");
        assert_eq!(lint0, LINT0_MASKED);
        assert_eq!(lint0.encode(), 0x1_0700);
        assert_eq!(lint1.encode(), 0x400);
        // One for another processor's UID does not apply; one for ours
        // does, active low, on LINT0.
        let table = madt(&[
            &local_apic(5, 2),
            &nmi(4, 0b11, 1),
            &nmi(5, 0b11 | 0b0100, 0),
        ]);
        let table = Madt::read(&table).expect("madt");
        let [lint0, lint1] = lint_entries(&table, 2).expect("lints");
        assert_eq!(lint0.delivery, LintDelivery::Nmi);
        assert_eq!(lint0.polarity, PinPolarity::ActiveLow);
        assert!(!lint0.masked);
        assert_eq!(lint1, LINT1_MASKED);
        // With no local APIC entry for this ID, only 0xFF applies.
        let [_, lint1] = lint_entries(&table, 9).expect("lints");
        assert_eq!(lint1, LINT1_MASKED);
        // The first entry for an input wins.
        let table = madt(&[&nmi(0xFF, 0, 1), &nmi(0xFF, 0b11, 1)]);
        let table = Madt::read(&table).expect("madt");
        let [_, lint1] = lint_entries(&table, 0).expect("lints");
        assert_eq!(lint1.polarity, PinPolarity::ActiveHigh);
        // Refusals.
        let table = madt(&[&nmi(0xFF, 0, 2)]);
        let table = Madt::read(&table).expect("madt");
        assert_eq!(lint_entries(&table, 0), Err(InterruptError::NmiInput(2)));
        let table = madt(&[&nmi(0xFF, 0b10, 1)]);
        let table = Madt::read(&table).expect("madt");
        assert_eq!(lint_entries(&table, 0), Err(InterruptError::NmiFlags));
        let _ = (Polarity::Conforming, Trigger::Conforming);
    }

    #[test]
    fn the_local_writes_enable_first_and_mask_the_timer() {
        let writes = local_writes([LINT0_MASKED, LINT1_MASKED]);
        let offsets: Vec<usize> = writes.iter().map(|&(offset, _)| offset).collect();
        assert_eq!(
            offsets,
            [0x80, 0xF0, 0x320, 0x380, 0x3E0, 0x370, 0x350, 0x360, 0x280]
        );
        // Spurious vector 255 with the software enable, before any entry.
        assert_eq!(writes[1].1, 0x1FF);
        // The timer one-shot and masked on its vector, stopped, divided by 16
        // (code 0b0011).
        assert_eq!(writes[2].1, 0x1_0030);
        assert_eq!(writes[3].1, 0);
        assert_eq!(writes[4].1, 0b0011);
        assert_eq!(Divide::new(DIVISOR).map(Divide::encode), Ok(DIVIDE_BY_16));
        assert_eq!(writes[5].1, 0x1_0031);
        assert_eq!(writes[6].1, 0x1_0700);
        assert_eq!(writes[7].1, 0x1_0400);
    }

    #[test]
    fn read_back_ignores_only_status_bits_and_the_error_status() {
        assert!(reads_back(0x320, 0x1_0030, 0x1_1030));
        assert!(reads_back(0x360, 0x400, 0x4400));
        assert!(!reads_back(0x320, 0x1_0030, 0x3_0030));
        assert!(!reads_back(0xF0, 0x1FF, 0x0FF));
        assert!(!reads_back(0x80, 0, 0x10));
        assert!(reads_back(0x280, 0, 0x40));
    }

    #[test]
    fn every_io_controller_is_listed_and_every_input_masked() {
        let first = io_apic(0, 0xFEC0_0000, 0);
        let second = io_apic(1, 0xFEC0_1000, 24);
        let table = madt(&[&local_apic(0, 0), &first, &second]);
        let table = Madt::read(&table).expect("madt");
        let found: Vec<_> = io_controllers(&table).collect();
        assert_eq!(
            found,
            [
                IoController {
                    id: 0,
                    address: 0xFEC0_0000,
                    base: 0
                },
                IoController {
                    id: 1,
                    address: 0xFEC0_1000,
                    base: 24
                }
            ]
        );
        assert_eq!(io_inputs(0xFEC0_0000, 23), Ok(24));
        assert_eq!(io_inputs(0xFEC0_0000, 119), Ok(120));
        assert_eq!(
            io_inputs(0xFEC0_0000, 120),
            Err(InterruptError::IoInputs {
                address: 0xFEC0_0000,
                inputs: 121
            })
        );
        assert_eq!(io_mask(0, 23), Some([(0x10, 0x1_0000), (0x11, 0)]));
        assert_eq!(io_mask(23, 23), Some([(0x3E, 0x1_0000), (0x3F, 0)]));
        assert_eq!(io_mask(24, 23), None);
        assert!(io_masked(0x1_0000));
        assert!(!io_masked(0x30));
    }

    #[test]
    fn the_hpet_base_must_be_set_and_aligned() {
        assert_eq!(check_hpet_base(0xFED0_0000), Ok(()));
        // The last is unaligned, so refused before its 400h bytes, which
        // would end exactly at 2^64, matter.
        for bad in [0, 0xFED0_0010, 0xFFFF_FFFF_FFFF_FC00] {
            assert_eq!(check_hpet_base(bad), Err(TimerError::HpetBase(bad)));
        }
        // On a page boundary the registers cannot wrap: the last page's end
        // at 2^64 - 0xC00. Past 2^52, the device mapping refuses it.
        assert_eq!(check_hpet_base(0xFFFF_FFFF_FFFF_F000), Ok(()));
    }

    /// An HPET table of `length` bytes with its base at `base` in address
    /// space `space`, its checksum right.
    fn hpet_bytes(length: usize, space: u8, base: u64) -> Vec<u8> {
        let mut table = vec![0u8; length.max(44)];
        table[..4].copy_from_slice(b"HPET");
        table[4..8].copy_from_slice(&(length as u32).to_le_bytes());
        table[8] = 1;
        table[36..40].copy_from_slice(&0x8086_A201u32.to_le_bytes());
        table[40] = space;
        if length >= 52 {
            table[44..52].copy_from_slice(&base.to_le_bytes());
        }
        table.truncate(length);
        let sum = table.iter().fold(0u8, |sum, b| sum.wrapping_add(*b));
        table[9] = 0u8.wrapping_sub(sum);
        table
    }

    #[test]
    fn a_malformed_hpet_table_is_refused_with_its_reason() {
        let base = |bytes: Vec<u8>| {
            let table = hpet::Description::read(&bytes).expect("accepted by the reader");
            hpet_base(&table)
        };
        assert_eq!(base(hpet_bytes(56, 0, 0xFED0_0000)), Ok(0xFED0_0000));
        // The reader refuses the table too short or in I/O space while the
        // ACPI tables are read (`kernel/src/acpi.rs`); what it accepts can
        // still have a base unaligned or zero.
        assert_eq!(
            base(hpet_bytes(56, 0, 0xFED0_0400)),
            Err(TimerError::HpetBase(0xFED0_0400))
        );
        assert_eq!(base(hpet_bytes(56, 0, 0)), Err(TimerError::HpetBase(0)));
        assert_eq!(
            fallback_line(TimerError::HpetBase(0xFED0_0400)).as_str(),
            "BISMUTH KERNEL CLOCK FALLBACK to the interval timer: the HPET's base is zero or \
             unaligned: 0xfed00400"
        );
        // Every listed table refused: the last one's reason, as the ACPI
        // lines word it.
        let refused = crate::acpi::AcpiError::Hpet {
            at: 0xF77_7000,
            error: bismuth_timers::Error::Table(bismuth_acpi::Error::BadChecksum),
        };
        assert_eq!(
            refused_hpet_line(&refused).as_str(),
            "BISMUTH KERNEL CLOCK FALLBACK to the interval timer: the HPET table at 0xf777000 \
             fails its checksum"
        );
    }

    #[test]
    fn every_hpet_timer_has_its_interrupt_turned_off_and_nothing_else() {
        // QEMU's timer 0 as its firmware might leave it: periodic-capable,
        // 64-bit, routes to inputs 2 and 8 (bits 34 and 40), routed to 2,
        // level, enabled, periodic.
        let read = 1 << 34 | 1 << 40 | 0b11_0000 | 2 << 9 | 1 << 3 | 1 << 2 | 1 << 1;
        assert_eq!(hpet_timer_off(read), read & !(1 << 2));
        assert!(hpet_timer_is_off(read & !(1 << 2)));
        assert!(!hpet_timer_is_off(read));
        // Already off: written back the same.
        let off = read & !(1 << 2);
        assert_eq!(hpet_timer_off(off), off);
        // Message delivery on and enabled, the reserved bits as read.
        let message = 1 << 15 | 1 << 14 | 1 << 2 | 1 << 31;
        assert_eq!(hpet_timer_off(message), message & !(1 << 2));
        // QEMU's timer 0 as it resets, enabled: routes 0x00ff0104, route 0,
        // which the library refuses; the same bits, the enable cleared.
        let qemu = 0x00FF_0104_0000_0030 | 1 << 2;
        let mut refused = bismuth_timers::hpet::TimerConfiguration::decode(qemu);
        refused.enabled = false;
        assert!(refused.apply(qemu).is_err());
        assert_eq!(hpet_timer_off(qemu), 0x00FF_0104_0000_0030);
        assert!(hpet_timer_is_off(hpet_timer_off(qemu)));
    }

    #[test]
    fn the_other_local_entries_follow_the_count_of_entries() {
        // QEMU's: version 14h, six entries.
        assert_eq!(
            other_entries(0x0005_0014),
            [Some(LVT_PERFORMANCE), Some(LVT_THERMAL), None]
        );
        assert_eq!(other_entries(0x0003_0011), [None, None, None]);
        assert_eq!(other_entries(0x0004_0011), [Some(0x340), None, None]);
        assert_eq!(
            other_entries(0x0006_0015),
            [Some(0x340), Some(0x330), Some(0x2F0)]
        );
        assert_eq!(other_entries(0x00FF_0015), other_entries(0x0006_0015));
        // Masked with its vector and delivery mode kept, status bits off.
        assert_eq!(masked_entry(0), 0x1_0000);
        assert_eq!(masked_entry(0x400), 0x1_0400);
        assert_eq!(masked_entry(0x1_10FE), 0x1_00FE);
        assert!(reads_back(LVT_THERMAL, 0x1_0000, 0x1_1000));
        assert!(!reads_back(LVT_PERFORMANCE, 0x1_0400, 0x400));
        assert!(!reads_back(LVT_CMCI, 0x1_0000, 0));
    }

    #[test]
    fn a_vector_in_service_or_requested_stops_the_kernel_and_is_named() {
        assert_eq!(check_idle([0; 8], [0; 8]), Ok(()));
        let mut in_service = [0; 8];
        in_service[1] = 1 << 16;
        let mut requested = [0; 8];
        requested[1] = 1 | 1 << 1;
        requested[7] = 1 << 31;
        let error = check_idle(in_service, requested);
        assert_eq!(
            error,
            Err(InterruptError::Pending {
                in_service,
                requested
            })
        );
        assert!(check_idle([0; 8], requested).is_err());
        assert!(check_idle(in_service, [0; 8]).is_err());
        assert_eq!(vectors_in(requested).collect::<Vec<_>>(), [32, 33, 255]);
        assert_eq!(
            interrupt_error_line(error.unwrap_err()).as_str(),
            "BISMUTH KERNEL INTERRUPTS ERROR: before interrupts are on: in-service=48 \
             requested=32,33,255"
        );
        assert_eq!(
            interrupt_error_line(InterruptError::Pending {
                in_service: [0; 8],
                requested: [u32::MAX; 8]
            })
            .as_str(),
            "BISMUTH KERNEL INTERRUPTS ERROR: before interrupts are on: in-service=none \
             requested=0,1,2,3,4,5,..."
        );
    }

    #[test]
    fn a_counter_read_in_halves_keeps_the_low_half_with_its_high_half() {
        assert_eq!(counter_from_halves(1, 5, 1, 9), 0x1_0000_0005);
        // The low half wrapped between the reads: the second pair.
        assert_eq!(counter_from_halves(1, 0xFFFF_FFFF, 2, 3), 0x2_0000_0003);
    }

    #[test]
    fn tallies_count_through_wraps() {
        let mut up = Tally::new(Counter::Up64, 7);
        assert_eq!(up.advance(12), Ok(5));
        let mut up32 = Tally::new(Counter::Up32, 0xFFFF_FFF0);
        assert_eq!(up32.advance(0x10), Ok(0x20));
        assert_eq!(up32.advance(0x30), Ok(0x40));
        let mut down = Tally::new(Counter::Down16, 5);
        assert_eq!(down.advance(1), Ok(4));
        // Through the reload: 1, then 0 (65536), then down from 0xFFFF.
        assert_eq!(down.advance(0), Ok(5));
        assert_eq!(down.advance(0xFFF0), Ok(21));
        assert_eq!(down.advance(0xFFF0), Ok(21));
    }

    #[test]
    fn a_clock_that_goes_backwards_or_stops_is_refused() {
        // A 64-bit counter lower than before, by one or by a lot.
        let mut up = Tally::new(Counter::Up64, 1000);
        assert_eq!(up.advance(1001), Ok(1));
        assert_eq!(
            up.advance(1000),
            Err(TimerError::Backwards {
                from: 1001,
                to: 1000
            })
        );
        let mut reversed = Tally::new(Counter::Up64, u64::MAX - 100);
        assert_eq!(
            reversed.advance(u64::MAX - 200),
            Err(TimerError::Backwards {
                from: u64::MAX - 100,
                to: u64::MAX - 200
            })
        );
        // A 32-bit one: a wrap is a step forward, half the range is not.
        let mut up32 = Tally::new(Counter::Up32, 0xFFFF_FF00);
        assert_eq!(up32.advance(0x100), Ok(0x200));
        assert_eq!(up32.advance(0x8000_00FF), Ok(0x8000_01FF));
        let mut up32 = Tally::new(Counter::Up32, 0x100);
        assert_eq!(
            up32.advance(0xFF),
            Err(TimerError::Backwards {
                from: 0x100,
                to: 0xFF
            })
        );
        // Still: refused at the STALL_READS-th unchanged reading, not
        // before, and a move starts the count again.
        for counter in [Counter::Up64, Counter::Up32, Counter::Down16] {
            let mut still = Tally::new(counter, 5);
            for _ in 1..STALL_READS {
                assert_eq!(still.advance(5), Ok(0));
            }
            assert_eq!(
                still.advance(5),
                Err(TimerError::StoppedWaiting(STALL_READS))
            );
            let mut moving = Tally::new(counter, 5);
            for _ in 1..STALL_READS {
                assert_eq!(moving.advance(5), Ok(0));
            }
            let next = if counter == Counter::Down16 { 4 } else { 6 };
            assert_eq!(moving.advance(next), Ok(1));
            for _ in 1..STALL_READS {
                assert_eq!(moving.advance(next), Ok(1));
            }
        }
        assert_eq!(STALL_READS, ADVANCE_READS);
    }

    #[test]
    fn a_wait_returns_the_count_its_condition_saw() {
        // A clock that moves one tick a read, and a tick counter that goes
        // up every time it is read, as if a tick landed between any two
        // reads: the wait must give back the very value its condition saw.
        let mut clock = 0u64;
        let mut read = || {
            clock += 1;
            clock
        };
        let mut count = 0u64;
        let mut tally = Tally::new(Counter::Up64, read());
        let (at, seen) = wait(
            &mut tally,
            1000,
            10,
            &mut read,
            || {
                count += 1;
                Some(count).filter(|&c| c >= 3)
            },
            || {},
        )
        .expect("wait");
        assert_eq!((at, seen), (3, Some(3)));
        // Its time runs out: the ticks by then and no value.
        let mut tally = Tally::new(Counter::Up64, 0);
        let mut clock = 0;
        assert_eq!(
            wait(
                &mut tally,
                5,
                100,
                || {
                    clock += 1;
                    clock
                },
                || None::<u64>,
                || {}
            ),
            Ok((5, None))
        );
        // Its turns run out first.
        let mut tally = Tally::new(Counter::Up64, 0);
        let mut clock = 0;
        assert_eq!(
            wait(
                &mut tally,
                1000,
                7,
                || {
                    clock += 1;
                    clock
                },
                || None::<u64>,
                || {}
            ),
            Err(TimerError::SpinLimit(7))
        );
    }

    #[test]
    fn the_wait_never_polls_past_its_turn_budget() {
        let mut tally = Tally::new(Counter::Up64, 0);
        let mut reads = 0;
        let mut polls = 0;
        let result = wait(
            &mut tally,
            1000,
            7,
            || {
                reads += 1;
                reads
            },
            || {
                polls += 1;
                (polls == 8).then_some(())
            },
            || {},
        );
        assert_eq!(result, Err(TimerError::SpinLimit(7)));
        assert_eq!((reads, polls), (7, 7));
    }

    #[test]
    fn the_ticks_counted_are_those_the_waits_saw() {
        let hpet = bismuth_timers::hpet::period_rate(10_000_000).expect("rate");
        // Every read of the counter finds one more tick: a count read again
        // after the condition would give eleven, and a first read again
        // would start one late.
        let mut clock = 0u64;
        let mut count = 0u64;
        let (ticks, elapsed) = count_ticks(
            hpet,
            Counter::Up64,
            || {
                clock += 1000;
                clock
            },
            || {
                count += 1;
                count
            },
            || {},
        )
        .expect("ticks");
        assert_eq!(ticks, TICKS);
        // Read 1 before, 2 seen first (one clock read in), then 3 to 12:
        // ten clock reads of 10 us each.
        assert_eq!(elapsed, 100_000);
        // A timer that never fires: the first wait's line, after its time.
        let mut clock = 0u64;
        assert_eq!(
            count_ticks(
                hpet,
                Counter::Up64,
                || {
                    clock += 100_000;
                    clock
                },
                || 0,
                || {}
            ),
            Err(TimerError::NoTick(FIRST_TICK_WAIT_NS / 1000))
        );
        // Ticks that stop three after the first: the second wait's, with
        // the three.
        let mut clock = 0u64;
        let mut count = 0u64;
        assert_eq!(
            count_ticks(
                hpet,
                Counter::Up64,
                || {
                    clock += 1_000_000;
                    clock
                },
                || {
                    count = (count + 1).min(5);
                    count
                },
                || {}
            ),
            Err(TimerError::MissingTicks(3))
        );
        // A clock that stops: its own line, not a missing tick.
        assert_eq!(
            count_ticks(hpet, Counter::Up64, || 42, || 0, || {}),
            Err(TimerError::StoppedWaiting(STALL_READS))
        );
        // One that runs backwards: its own line too.
        let mut clock = u64::MAX;
        assert_eq!(
            count_ticks(
                hpet,
                Counter::Up64,
                || {
                    clock -= 1;
                    clock
                },
                || 0,
                || {}
            ),
            Err(TimerError::Backwards {
                from: u64::MAX - 1,
                to: u64::MAX - 2
            })
        );
    }

    #[test]
    fn the_second_wait_reports_a_backwards_clock_before_reading_another_tick() {
        let hpet = bismuth_timers::hpet::period_rate(10_000_000).expect("rate");
        let mut clock = [10, 20, 35, 31].into_iter();
        let mut ticks = [0, 1, 2].into_iter();
        let mut pauses = 0;
        let result = count_ticks(
            hpet,
            Counter::Up64,
            || clock.next().expect("extra clock read"),
            || ticks.next().expect("extra tick read"),
            || pauses += 1,
        );
        assert_eq!(result, Err(TimerError::Backwards { from: 35, to: 31 }));
        // The first tick was seen at 20. Only the turn at 35 paused.
        assert_eq!((clock.len(), ticks.len(), pauses), (0, 0, 1));
    }

    #[test]
    fn the_second_wait_reports_a_stopped_clock_before_reading_another_tick() {
        let hpet = bismuth_timers::hpet::period_rate(10_000_000).expect("rate");
        let (mut reads, mut polls, mut pauses) = (0, 0, 0);
        let result = count_ticks(
            hpet,
            Counter::Up64,
            || {
                reads += 1;
                reads.min(2)
            },
            || {
                polls += 1;
                u64::from(polls > 1)
            },
            || pauses += 1,
        );
        assert_eq!(result, Err(TimerError::StoppedWaiting(STALL_READS)));
        // Initial samples, then the first tick. The last unchanged reading
        // ends the second wait before it polls the ticks or pauses again.
        assert_eq!(reads, 2 + STALL_READS);
        assert_eq!(polls, 2 + STALL_READS - 1);
        assert_eq!(pauses, STALL_READS - 1);
    }

    #[test]
    fn the_hpet_and_the_interval_timer_must_agree() {
        let hpet = bismuth_timers::hpet::period_rate(10_000_000).expect("rate");
        // 10 ms of the HPET bracketing 11,932 interval-timer ticks
        // (10,000,152 ns): they agree.
        let agreed = check_clocks(hpet, 999_990, 1_000_010, 11_932, 1).expect("agree");
        assert_eq!(agreed.attempt, 1);
        assert_eq!(agreed.hpet, 10_000_000);
        assert_eq!(agreed.pit, 10_000_152);
        // The HPET's period stated twice what it is: its 10 ms read as
        // 20 ms against the interval timer's 10 ms.
        let doubled = bismuth_timers::hpet::period_rate(20_000_000).expect("rate");
        assert_eq!(
            check_clocks(doubled, 999_990, 1_000_010, 11_932, 3),
            Err(TimerError::Disagree {
                hpet: 20_000_000,
                pit: 10_000_152
            })
        );
        // At the tolerance's edges: within 1% under the bracket's low end,
        // and 1% over its high end, they agree; past them, not (one
        // interval-timer tick is 838 ns, so the figures keep clear of it).
        let ticks_for = |ns: u64| {
            bismuth_timers::pit::RATE
                .to_ticks(ns, Rounding::Nearest)
                .expect("ticks")
        };
        let exactly = 1_000_000;
        for (ns, agrees) in [
            (9_901_000, true),
            (9_899_000, false),
            (10_099_000, true),
            (10_101_000, false),
        ] {
            assert_eq!(
                check_clocks(hpet, exactly, exactly, ticks_for(ns), 1).is_ok(),
                agrees,
                "{ns}"
            );
        }
        // A multi-millisecond bracket cannot establish agreement.
        assert!(check_clocks(hpet, 900_000, 1_200_000, ticks_for(11_000_000), 2).is_err());
        assert_eq!(CHECK_ATTEMPTS, 3);
    }

    #[test]
    fn clock_comparison_bounds_and_rounding() {
        let hpet = Rate::hz(100_000_000).expect("rate");
        assert!(check_clocks(hpet, 995_000, 1_005_000, 11_932, 3).is_ok());
        assert_eq!(
            check_clocks(hpet, 995_000, 1_005_001, 11_932, 1),
            Err(TimerError::ClockBracketWide(100_010))
        );
        // 3 GHz: a width of 300001 ticks is 100000 1/3 ns.
        let fractional = Rate::hz(3_000_000_000).expect("rate");
        assert!(check_clocks(fractional, 29_850_001, 30_150_001, 11_932, 1).is_ok());
        assert_eq!(
            check_clocks(fractional, 29_850_001, 30_150_002, 11_932, 1),
            Err(TimerError::ClockBracketWide(100_001))
        );
    }

    #[test]
    fn clock_comparison_rejects_reversed_bounds() {
        let hpet = Rate::hz(100_000_000).expect("rate");
        assert_eq!(
            check_clocks(hpet, 1_000_010, 999_990, 11_932, 1),
            Err(TimerError::ClockBracketReversed {
                low: 1_000_010,
                high: 999_990
            })
        );
    }

    #[test]
    fn clock_comparison_rejects_conversion_overflow() {
        let slow = Rate::hz(1).expect("rate");
        // Width, low endpoint, high endpoint, and PIT independently.
        for (low, high, pit, failed) in [
            (0, u64::MAX, 11_932, u64::MAX),
            (u64::MAX, u64::MAX, 11_932, u64::MAX),
        ] {
            assert_eq!(
                check_clocks(slow, low, high, pit, 1),
                Err(TimerError::TickCount(failed))
            );
        }
        let two_ns = Rate::hz(500_000_000).expect("rate");
        assert_eq!(
            check_clocks(two_ns, u64::MAX / 2 + 1, u64::MAX / 2 + 2, 11_932, 1),
            Err(TimerError::TickCount(u64::MAX / 2 + 1))
        );
        assert_eq!(
            check_clocks(two_ns, u64::MAX / 2, u64::MAX / 2 + 1, 11_932, 1),
            Err(TimerError::TickCount(u64::MAX / 2 + 1))
        );
        let hpet = Rate::hz(100_000_000).expect("rate");
        assert_eq!(
            check_clocks(hpet, 1_000_000, 1_000_000, u64::MAX, 1),
            Err(TimerError::TickCount(u64::MAX))
        );
    }

    #[test]
    fn the_calibration_is_the_librarys_exact_arithmetic() {
        // QEMU's HPET: 100 MHz. 10 ms are 1 000 000 of its ticks.
        let hpet = bismuth_timers::hpet::period_rate(10_000_000).expect("rate");
        assert_eq!(calibration_ticks(hpet), Ok(1_000_000));
        // 625 000 local ticks in 1 000 000 HPET ticks: 62.5 MHz.
        assert_eq!(
            calibrated_rate(u32::MAX - 625_000, 1_000_000, hpet),
            Ok(62_500_000)
        );
        // The interval timer, 105/88 MHz: 10 ms round up to 11 932 ticks.
        let pit = bismuth_timers::pit::RATE;
        assert_eq!(calibration_ticks(pit), Ok(11_932));
        assert_eq!(calibrated_rate(0, 1, hpet), Err(TimerError::RanOut));
        assert_eq!(
            calibrated_rate(u32::MAX, 1, hpet),
            Err(TimerError::ZeroCount)
        );
        // Counted nothing over no time: still no count, not a bad interval.
        assert_eq!(
            calibrated_rate(u32::MAX, 0, hpet),
            Err(TimerError::ZeroCount)
        );
        // One tick in 10 000 s rounds to 0 Hz.
        assert_eq!(
            calibrated_rate(u32::MAX - 1, 1_000_000_000_000, hpet),
            Err(TimerError::ZeroCount)
        );
        assert_eq!(calibrated_rate(1, 0, hpet), Err(TimerError::Rate(0)));
        // Start bracketed by 0 and 4, end by 1000 and 1010: from 2 to 1005.
        assert_eq!(between_middles(4, 1000, 1010), 1003);
        assert_eq!(between_middles(0, 7, 7), 7);
    }

    /// A measurement of `rate` Hz with a bracket of `bracket` ns.
    fn m(rate: u64, bracket: u64) -> Measurement {
        Measurement { rate, bracket }
    }

    /// What [`settle`] gives for `rates`, each with a narrow bracket.
    fn settled(rates: &[u64]) -> Option<Calibration> {
        let taken: Vec<_> = rates.iter().map(|&rate| m(rate, 8_000)).collect();
        settle(&taken)
    }

    fn agreed(rate: u64, measured: u64, wide: u64) -> Option<Calibration> {
        Some(Calibration {
            rate,
            measured,
            wide,
            agreed: true,
        })
    }

    fn median(rate: u64, measured: u64, wide: u64) -> Option<Calibration> {
        Some(Calibration {
            rate,
            measured,
            wide,
            agreed: false,
        })
    }

    #[test]
    fn a_measurement_is_its_rate_and_the_width_of_its_brackets() {
        let hpet = bismuth_timers::hpet::period_rate(10_000_000).expect("rate");
        // Start bracketed by 0 and 4, end by 1_000_000 and 1_000_006: ten
        // HPET ticks of bracket, 100 ns; 1_000_001 ticks between the
        // middles.
        assert_eq!(
            measurement(u32::MAX - 625_000, 4, 1_000_000, 1_000_006, hpet),
            Ok(m(62_499_938, 100))
        );
        // The interval timer's ticks round up to whole nanoseconds.
        let pit = bismuth_timers::pit::RATE;
        assert_eq!(
            measurement(u32::MAX - 625_000, 1, 11_932, 11_932, pit).map(|m| m.bracket),
            Ok(839)
        );
        // A stall after the start's first reading: the bracket says so.
        assert_eq!(
            measurement(u32::MAX - 625_000, 100_000, 1_100_000, 1_100_004, hpet).map(|m| m.bracket),
            Ok(1_000_040)
        );
        // Its refusals are those of the rate.
        assert_eq!(
            measurement(0, 4, 1_000_000, 1_000_006, hpet),
            Err(TimerError::RanOut)
        );
        assert_eq!(
            measurement(u32::MAX, 4, 1_000_000, 1_000_006, hpet),
            Err(TimerError::ZeroCount)
        );
    }

    #[test]
    fn two_measurements_that_agree_settle_the_rate() {
        // All agree: the first two, their mean.
        assert_eq!(
            settled(&[62_900_000, 63_000_000, 62_950_000]),
            agreed(62_950_000, 3, 0)
        );
        assert_eq!(settled(&[62_900_000, 63_000_000]), agreed(62_950_000, 2, 0));
        // One alone is not corroborated: itself, as the median.
        assert_eq!(settled(&[62_900_000]), median(62_900_000, 1, 0));
        // One outlier first, in the middle, last.
        assert_eq!(
            settled(&[66_035_689, 62_900_000, 63_000_000]),
            agreed(62_950_000, 3, 0)
        );
        assert_eq!(
            settled(&[62_900_000, 59_674_197, 63_000_000]),
            agreed(62_950_000, 3, 0)
        );
        assert_eq!(
            settled(&[62_900_000, 63_000_000, 66_035_689]),
            agreed(62_950_000, 3, 0)
        );
        // Two outliers; two outliers that agree with each other come first
        // and win, which is why a stall is first looked for in the
        // brackets.
        assert_eq!(
            settled(&[59_674_197, 59_700_000, 63_000_000]),
            agreed(59_687_098, 3, 0)
        );
        assert_eq!(
            settled(&[66_035_689, 62_900_000, 59_674_197, 63_000_000]),
            agreed(62_950_000, 4, 0)
        );
        assert_eq!(
            settled(&[62_900_000, 66_035_689, 59_674_197, 63_000_000]),
            agreed(62_950_000, 4, 0)
        );
        // A later measurement agreeing with two earlier ones pairs with the
        // first of them.
        assert_eq!(
            settled(&[62_900_000, 63_300_000, 63_100_000]),
            agreed(63_000_000, 3, 0)
        );
    }

    #[test]
    fn with_no_two_agreeing_the_rate_is_the_median() {
        // Five apart: the middle one.
        assert_eq!(
            settled(&[66_000_000, 60_000_000, 63_000_000, 64_000_000, 62_000_000]),
            median(63_000_000, 5, 0)
        );
        // Only the first five count.
        assert_eq!(
            settled(&[
                66_000_000, 60_000_000, 63_000_000, 64_000_000, 62_000_000, 63_000_001
            ]),
            median(63_000_000, 5, 0)
        );
        // An even number: the mean of the middle two.
        assert_eq!(
            settled(&[66_000_000, 60_000_000, 63_000_000, 64_000_000]),
            median(63_500_000, 4, 0)
        );
        assert_eq!(settled(&[]), None);
    }

    #[test]
    fn a_measurement_with_a_wide_bracket_is_set_aside() {
        let wide = WIDEST_BRACKET_NS + 1;
        // At the bound: kept; one past it: set aside, so a stalled pair
        // that agrees cannot settle the rate.
        assert_eq!(
            settle(&[m(62_900_000, WIDEST_BRACKET_NS), m(63_000_000, 8_000)]),
            agreed(62_950_000, 2, 0)
        );
        assert_eq!(
            settle(&[
                m(59_674_197, wide),
                m(59_700_000, wide),
                m(62_900_000, 8_000),
                m(63_000_000, 8_000),
            ]),
            agreed(62_950_000, 4, 2)
        );
        // Set aside even when it would agree, before or after.
        assert_eq!(
            settle(&[m(62_900_000, 8_000), m(63_000_000, u64::MAX)]),
            median(62_900_000, 2, 1)
        );
        assert_eq!(
            settle(&[m(63_000_000, wide), m(62_900_000, 8_000)]),
            median(62_900_000, 2, 1)
        );
        // The median is of the narrow ones.
        assert_eq!(
            settle(&[
                m(10, wide),
                m(60_000_000, 8_000),
                m(63_000_000, 8_000),
                m(66_000_000, 8_000),
                m(20, wide),
            ]),
            median(63_000_000, 5, 2)
        );
        // Every one wide: the median of them all.
        assert_eq!(
            settle(&[
                m(66_000_000, wide),
                m(60_000_000, wide),
                m(63_000_000, wide)
            ]),
            median(63_000_000, 3, 3)
        );
        assert_eq!(MEASUREMENTS, 5);
    }

    #[test]
    fn agreement_is_relative_and_holds_at_the_extremes() {
        // 0.5% of the lower: 62_500_000 and 62_812_500 agree, one more Hz
        // does not; in either order.
        assert!(agree(62_500_000, 62_812_500));
        assert!(agree(62_812_500, 62_500_000));
        assert!(!agree(62_500_000, 62_812_501));
        assert!(!agree(62_812_501, 62_500_000));
        assert!(agree(0, 0));
        assert!(!agree(0, 1));
        assert!(agree(u64::MAX, u64::MAX));
        assert!(agree(u64::MAX - u64::MAX / 201, u64::MAX));
        assert!(!agree(u64::MAX - u64::MAX / 200, u64::MAX));
        assert!(!agree(1, u64::MAX));
        // The mean of the largest rates does not overflow, and rounds down.
        assert_eq!(
            settled(&[u64::MAX, u64::MAX - 1]),
            agreed(u64::MAX - 1, 2, 0)
        );
        assert_eq!(settled(&[u64::MAX, 1]), median(u64::MAX / 2 + 1, 2, 0));
        assert_eq!(settled(&[3, 3]), agreed(3, 2, 0));
        assert_eq!(settled(&[0, 0]), agreed(0, 2, 0));
    }

    #[test]
    fn the_periodic_count_is_the_rate_over_the_rate_asked() {
        // The requested period at 60 Hz is not a whole number of nanoseconds.
        // The three rates straddle a half count (62,499,990 / 60).
        assert_eq!(periodic_count(62_499_990, 60), Ok(1_041_667));
        assert_eq!(periodic_count(62_499_989, 60), Ok(1_041_666));
        assert_eq!(periodic_count(62_499_991, 60), Ok(1_041_667));
        assert_eq!(periodic_count(62_499_990, 100), Ok(625_000));
        // The two sides of half a count for the largest (odd) divisor.
        assert_eq!(
            periodic_count(u64::MAX / 2, u64::MAX),
            Err(TimerError::Rate(u64::MAX / 2))
        );
        assert_eq!(periodic_count(u64::MAX / 2 + 1, u64::MAX), Ok(1));
        assert_eq!(periodic_count(u64::MAX, u64::MAX), Ok(1));
        assert_eq!(periodic_count(0, 100), Err(TimerError::Rate(0)));
        assert_eq!(periodic_count(25, 0), Ok(25)); // A zero request means 1 Hz.
        let last = u64::from(u32::MAX) * 2;
        assert_eq!(periodic_count(last - 1, 2), Ok(u32::MAX));
        assert_eq!(periodic_count(last, 2), Ok(u32::MAX));
        assert_eq!(periodic_count(last + 1, 2), Err(TimerError::Rate(last + 1)));
        assert_eq!(periodic_count(62_500_000, 100), Ok(625_000));
        assert_eq!(periodic_count(1_000_000_150, 100), Ok(10_000_002));
        assert_eq!(periodic_count(49, 100), Err(TimerError::Rate(49)));
        assert_eq!(periodic_count(1 << 40, 100), Err(TimerError::Rate(1 << 40)));
    }

    #[test]
    fn elapsed_bounds_keep_the_percentage_of_partial_hundreds() {
        assert_eq!(elapsed_bounds(1, 20_000_000), Ok((50, 35)));
        assert_eq!(elapsed_bounds(99, 1_000_000_000), Ok((99, 69)));
        assert!(check_elapsed(1, 20_000_000, 34).is_err());
        assert_eq!(check_elapsed(1, 20_000_000, 35), Ok(()));
        // Floor fractional nanoseconds, then floor the percentage of that time.
        assert_eq!(elapsed_bounds(1, 30_000_000), Ok((33, 23)));
        assert_eq!(elapsed_bounds(1, 3), Ok((333_333_333, 233_333_333)));
        assert_eq!(elapsed_bounds(0, 0), Ok((0, 0)));
        assert_eq!(elapsed_bounds(1, 0), Ok((1_000_000_000, 700_000_000)));
    }

    #[test]
    fn elapsed_bounds_refuse_only_an_overflowing_result() {
        assert_eq!(
            elapsed_bounds(u64::MAX, u64::MAX),
            Ok((1_000_000_000, 700_000_000))
        );
        assert_eq!(
            elapsed_bounds(u64::MAX, 1_000_000_000),
            Ok((u64::MAX, 12_912_720_851_596_686_130))
        );
        let last = u64::MAX / 2;
        assert_eq!(
            elapsed_bounds(last, 500_000_000),
            Ok((u64::MAX - 1, 12_912_720_851_596_686_129))
        );
        assert_eq!(
            elapsed_bounds(last + 1, 500_000_000),
            Err(TimerError::TickCount(last + 1))
        );
    }

    #[test]
    fn the_ticks_are_held_to_their_time_from_below_only() {
        assert_eq!(elapsed_bounds(10, 100), Ok((100_000_000, 70_000_000)));
        assert_eq!(check_elapsed(10, 100, 100_000_000), Ok(()));
        assert_eq!(check_elapsed(10, 100, 70_000_000), Ok(()));
        assert_eq!(check_elapsed(10, 100, u64::MAX), Ok(()));
        assert_eq!(
            check_elapsed(10, 100, 69_999_999),
            Err(TimerError::Early {
                elapsed: 69_999,
                least: 70_000
            })
        );
        // A timer twice as fast as asked: refused.
        assert!(check_elapsed(10, 100, 50_000_000).is_err());
        // An absurd tick count: refused, not wrapped or saturated.
        assert_eq!(
            elapsed_bounds(u64::MAX / 1000, 100),
            Err(TimerError::TickCount(u64::MAX / 1000))
        );
        assert_eq!(
            check_elapsed(u64::MAX, 100, 0),
            Err(TimerError::TickCount(u64::MAX))
        );
        assert!(elapsed_bounds(u64::MAX / 1_000_000_000, 1).is_ok());
        // The waits are seconds, and the slowest fits in the turns allowed
        // at a fifth of a microsecond a turn.
        assert_eq!(FIRST_TICK_WAIT_NS, 2_000_000_000);
        assert_eq!(TICKS_WAIT_NS, 5_000_000_000);
        // The turns each wait allows, and a turn of 50 ns still fits its
        // time.
        assert_eq!(turn_limit(CALIBRATION_NS), 200_000);
        assert_eq!(turn_limit(FIRST_TICK_WAIT_NS), 40_000_000);
        assert_eq!(turn_limit(TICKS_WAIT_NS), 100_000_000);
        assert_eq!(turn_limit(1), 1);
        for ns in [CALIBRATION_NS, CHECK_NS, FIRST_TICK_WAIT_NS, TICKS_WAIT_NS] {
            assert!(turn_limit(ns) * LEAST_TURN_NS >= ns);
        }
    }

    #[test]
    fn late_ticks_are_not_refused() {
        // Under QEMU on a busy host: ten ticks in 155,984 us and 170,007 us.
        assert!(check_elapsed(10, 100, 155_984_000).is_ok());
        assert!(check_elapsed(10, 100, 170_007_000).is_ok());
    }

    #[test]
    fn the_lines_say_what_was_found() {
        assert_eq!(
            pic_line(Some((0xFF, 0xFF))).as_str(),
            "BISMUTH KERNEL PIC base=0x20 masks=0xff,0xff"
        );
        assert_eq!(pic_line(None).as_str(), "BISMUTH KERNEL PIC none");
        let report = LocalReport {
            id: 0,
            msr: 0xFEE0_0900,
            spurious: 0x1FF,
            timer: 0x1_0030,
            lint0: 0x1_0700,
            lint1: 0x400,
            error: 0x1_0031,
            status: 0,
            others: 2,
            returned: 1,
        };
        assert_eq!(
            local_line(&report).as_str(),
            "BISMUTH KERNEL LAPIC id=0 msr=0xfee00900 spurious=0x1ff timer=0x10030 \
             lint0=0x10700 lint1=0x400 error=0x10031 esr=0x0 others=2 returned=1"
        );
        let controller = IoController {
            id: 0,
            address: 0xFEC0_0000,
            base: 0,
        };
        assert_eq!(
            io_line(&controller, 0x20, 24, 24).as_str(),
            "BISMUTH KERNEL IOAPIC id=0 at=0xfec00000 gsi=0 version=0x20 inputs=24 masked=24"
        );
        let mut clock = ClockReport {
            clock: Clock::Hpet(0xFED0_0000),
            period: 10_000_000,
            bits: 64,
            started: true,
            timers: 3,
            check: Some(ClockCheck {
                attempt: 1,
                hpet: 10_000_012,
                pit: 10_000_152,
            }),
        };
        assert_eq!(
            clock_line(&clock).as_str(),
            "BISMUTH KERNEL CLOCK hpet at=0xfed00000 period=10000000 bits=64 started=1 \
             timers=3 checked=1 hpet=10000012ns pit=10000152ns"
        );
        clock.check = None;
        assert_eq!(
            clock_line(&clock).as_str(),
            "BISMUTH KERNEL CLOCK hpet at=0xfed00000 period=10000000 bits=64 started=1 \
             timers=3 checked=0"
        );
        clock.clock = Clock::Pit;
        assert_eq!(
            clock_line(&clock).as_str(),
            "BISMUTH KERNEL CLOCK pit channel=2 checked=0"
        );
        // The longest it can be fits.
        let longest = ClockReport {
            clock: Clock::Hpet(u64::MAX),
            period: u32::MAX,
            bits: 64,
            started: true,
            timers: 32,
            check: Some(ClockCheck {
                attempt: CHECK_ATTEMPTS,
                hpet: u64::MAX,
                pit: u64::MAX,
            }),
        };
        assert!(
            clock_line(&longest)
                .as_str()
                .ends_with("pit=18446744073709551615ns")
        );
        let mut timer = TimerReport {
            clock: Clock::Hpet(0xFED0_0000),
            calibration: Calibration {
                rate: 62_500_000,
                measured: 2,
                wide: 0,
                agreed: true,
            },
            count: 625_000,
            ticks: 10,
            elapsed: 100_012_345,
            stack: 1234,
        };
        assert_eq!(
            timer_line(&timer).as_str(),
            "BISMUTH KERNEL TIMER clock=hpet lapic=62500000 measured=2 wide=0 agreed=1 \
             divide=16 asked=100 count=625000 ticks=10 elapsed=100012us stack=1234"
        );
        timer.calibration = Calibration {
            rate: 63_000_000,
            measured: MEASUREMENTS as u64,
            wide: 3,
            agreed: false,
        };
        timer.elapsed = 2_000_000_000;
        timer.stack = 16_384;
        assert_eq!(
            timer_line(&timer).as_str(),
            "BISMUTH KERNEL TIMER clock=hpet lapic=63000000 measured=5 wide=3 agreed=0 \
             divide=16 asked=100 count=625000 ticks=10 elapsed=2000000us stack=16384"
        );
        assert_eq!(
            timer_error_line(TimerError::NoTick(2_000_000)).as_str(),
            "BISMUTH KERNEL TIMER ERROR: no tick within 2000000 us"
        );
        assert_eq!(
            timer_error_line(TimerError::Disagree {
                hpet: 20_000_000,
                pit: 10_000_152
            })
            .as_str(),
            "BISMUTH KERNEL TIMER ERROR: the HPET and the interval timer disagree: \
             hpet=20000000ns pit=10000152ns over the same stretch"
        );
        assert_eq!(
            timer_error_line(TimerError::StoppedWaiting(100_000)).as_str(),
            "BISMUTH KERNEL TIMER ERROR: the reference clock stopped: it read the same 100000 \
             times in a row"
        );
        assert_eq!(
            timer_error_line(TimerError::Backwards { from: 9, to: 8 }).as_str(),
            "BISMUTH KERNEL TIMER ERROR: the reference clock went backwards: from 0x9 to 0x8"
        );
        assert_eq!(
            timer_error_line(TimerError::Early {
                elapsed: 50_000,
                least: 70_000
            })
            .as_str(),
            "BISMUTH KERNEL TIMER ERROR: the ticks took 50000 us, less than the least 70000 us"
        );
        assert_eq!(
            interrupt_error_line(InterruptError::ReturnPathTick).as_str(),
            "BISMUTH KERNEL INTERRUPTS ERROR: a timer tick did not return as it must"
        );
        assert_eq!(
            timer_error_line(TimerError::ClockBracketWide(100_001)).as_str(),
            "BISMUTH KERNEL TIMER ERROR: the HPET comparison is inconclusive: bracket=100001ns exceeds 100000ns"
        );
        assert_eq!(
            timer_error_line(TimerError::ClockBracketReversed { low: 12, high: 10 }).as_str(),
            "BISMUTH KERNEL TIMER ERROR: the HPET comparison bounds are reversed: low=12 high=10 ticks"
        );
        // The longest timer lines fit too.
        for error in [
            TimerError::ClockBracketWide(u64::MAX),
            TimerError::ClockBracketReversed {
                low: u64::MAX,
                high: u64::MAX,
            },
            TimerError::TickCount(u64::MAX),
            TimerError::Backwards {
                from: u64::MAX,
                to: u64::MAX,
            },
            TimerError::Disagree {
                hpet: u64::MAX,
                pit: u64::MAX,
            },
            TimerError::HpetTimerOn(31),
        ] {
            let line = timer_error_line(error);
            assert!(
                line.as_str().len() < crate::acpi::Line::CAPACITY,
                "{}",
                line.as_str()
            );
        }
        assert_eq!(
            interrupt_error_line(InterruptError::Elsewhere {
                msr: 0xFEE0_0000,
                tables: 0xFEC0_0000
            })
            .as_str(),
            "BISMUTH KERNEL INTERRUPTS ERROR: the local interrupt controller is at 0xfee00000, \
             the ACPI tables say 0xfec00000"
        );
        // Every error line fits its line without being cut short.
        let longest = interrupt_error_line(InterruptError::X2Apic(u64::MAX));
        assert!(longest.as_str().ends_with("ffffffffffffffff"));
    }
}
