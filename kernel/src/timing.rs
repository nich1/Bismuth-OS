//! The decisions behind the kernel's first interrupts, apart from the reads
//! and writes they take (`docs/kernel.md`, "The interrupt controllers",
//! "Calibrating the timer", "The interrupt path" and "Who owns which
//! vector"): the vector table; the check of `IA32_APIC_BASE`; what the
//! local interrupt controller is written with, in what order, and what it
//! must read back; which non-maskable interrupt entries of the MADT apply
//! to the processor running; the I/O interrupt controllers the MADT lists
//! and the writes that mask their inputs; the check of the HPET's base; the
//! reading of a 64-bit counter in halves; the reference clocks' counters,
//! wrapping; the calibration arithmetic; the periodic count; the tolerance
//! the ticks are held to; and the lines. `kernel/src/controllers.rs` makes
//! the reads and writes.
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
    /// the spurious count did not go up by one, or a register changed.
    ReturnPath,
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
/// 5.2.12.13, which the reader returns as unknown) is not read: it is for
/// processors listed in x2APIC entries, and this processor runs in xAPIC
/// mode with an 8-bit ID.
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
        local::LVT_TIMER | local::LVT_LINT0 | local::LVT_LINT1 | local::LVT_ERROR => {
            read & !STATUS_BITS == written
        }
        _ => read == written,
    }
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
    /// The HPET table was refused by the reader.
    HpetTable(bismuth_timers::Error),
    /// The HPET's base, this address, is zero, not 4 KiB-aligned, or its
    /// registers would wrap past the top.
    HpetBase(u64),
    /// The HPET's capabilities register, this value, states a period of
    /// zero or one above 100 ns.
    HpetPeriod(u64),
    /// The reference clock did not move over this many reads.
    Stopped(u64),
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
    /// The ticks took this many microseconds, outside what the tolerance
    /// allows.
    Elapsed(u64),
}

/// Checks the HPET's base, `base`, before it is mapped: not zero, on a 4 KiB
/// boundary, and with its 400h bytes of registers not wrapping past the top
/// of the address range (the `bismuth-timers` table reader does not check
/// these).
pub fn check_hpet_base(base: u64) -> Result<(), TimerError> {
    let wraps = base.checked_add(hpet::REGISTERS_SIZE as u64).is_none();
    if base == 0 || !base.is_multiple_of(4096) || wraps {
        return Err(TimerError::HpetBase(base));
    }
    Ok(())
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
}

impl Tally {
    /// Starts at the reading `first`.
    pub fn new(counter: Counter, first: u64) -> Tally {
        Tally {
            counter,
            last: first,
            total: 0,
        }
    }

    /// Adds the ticks from the last reading to `raw`, and returns the ticks
    /// since the first.
    pub fn advance(&mut self, raw: u64) -> u64 {
        let moved = match self.counter {
            Counter::Up64 => hpet::elapsed(self.last, raw, true),
            Counter::Up32 => hpet::elapsed(self.last, raw, false),
            Counter::Down16 => self.last.wrapping_sub(raw) & 0xFFFF,
        };
        self.last = raw;
        self.total = self.total.saturating_add(moved);
        self.total
    }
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

/// The rate the periodic timer is asked for: 100 Hz.
pub const ASKED_HZ: u64 = 100;
/// The ticks the kernel lets arrive: 10, so 100 ms at [`ASKED_HZ`].
pub const TICKS: u64 = 10;

/// The periodic initial count for `asked` Hz on a timer that counts `rate`
/// Hz: `rate / asked`, rounded to the nearest, from 1 to 2^32 - 1.
pub fn periodic_count(rate: u64, asked: u64) -> Result<u32, TimerError> {
    let count = Rate::hz(rate)
        .and_then(|rate| rate.to_ticks(1_000_000_000 / asked.max(1), Rounding::Nearest))
        .map_err(|_| TimerError::Rate(rate))?;
    match u32::try_from(count) {
        Ok(count) if count > 0 => Ok(count),
        _ => Err(TimerError::Rate(rate)),
    }
}

/// How far the ticks' elapsed time may be from `ticks` periods of `asked`
/// Hz, in percent either way. QEMU without acceleration runs the guest at
/// the host's pace, interrupt delivery included: see `docs/kernel.md`,
/// "Calibrating the timer", for the runs this was chosen from.
pub const TOLERANCE_PERCENT: u64 = 10;

/// The elapsed time, in nanoseconds, that `ticks` periods of `asked` Hz take
/// exactly, and the least and most [`TOLERANCE_PERCENT`] allows.
pub fn elapsed_bounds(ticks: u64, asked: u64) -> (u64, u64, u64) {
    let exact = ticks.saturating_mul(1_000_000_000) / asked.max(1);
    let slack = exact / 100 * TOLERANCE_PERCENT;
    (exact, exact - slack, exact + slack)
}

/// Checks the time the ticks took, `elapsed` nanoseconds, against
/// [`elapsed_bounds`].
pub fn check_elapsed(ticks: u64, asked: u64, elapsed: u64) -> Result<(), TimerError> {
    let (_, least, most) = elapsed_bounds(ticks, asked);
    if (least..=most).contains(&elapsed) {
        Ok(())
    } else {
        Err(TimerError::Elapsed(elapsed / 1000))
    }
}

/// How long the kernel waits for the first tick: five periods.
pub fn first_tick_wait(asked: u64) -> u64 {
    5_000_000_000 / asked.max(1)
}

/// How long the kernel waits for all the ticks after the first: twice
/// their time.
pub fn ticks_wait(ticks: u64, asked: u64) -> u64 {
    ticks.saturating_mul(2_000_000_000) / asked.max(1)
}

/// The most turns a counted wait takes, whatever the reference clock
/// says: each turn reads the reference clock once, which under QEMU
/// without acceleration takes from about 0.1 to 2 microseconds (measured:
/// `docs/kernel.md`, "Calibrating the timer"), so this ends a wait whose
/// clock has stopped after a few seconds at most.
pub const SPIN_LIMIT: u64 = 4_000_000;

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
    /// How many times the spurious vector's handler ran for the kernel's
    /// own `int 255`.
    pub returned: u64,
}

/// `BISMUTH KERNEL LAPIC id=<n> msr=<value> spurious=<value> timer=<value>
/// lint0=<value> lint1=<value> error=<value> esr=<value> returned=<n>`.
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
/// started=<0 or 1>`, or `BISMUTH KERNEL CLOCK pit channel=2`: the
/// reference clock, and for the HPET whether the kernel had to start its
/// counter.
pub fn clock_line(clock: Clock, period: u32, bits: u32, started: bool) -> Line {
    let mut line = Line::new("BISMUTH KERNEL CLOCK ");
    line.push(clock.name());
    match clock {
        Clock::Hpet(at) => {
            line.push(" at=")
                .push_hex(at)
                .push(" period=")
                .push_decimal(u64::from(period))
                .push(" bits=")
                .push_decimal(u64::from(bits))
                .push(" started=")
                .push(if started { "1" } else { "0" });
        }
        Clock::Pit => {
            line.push(" channel=2");
        }
    }
    line
}

/// What the timer did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimerReport {
    /// The reference clock.
    pub clock: Clock,
    /// The local timer's measured rate, in Hz, after the divisor.
    pub rate: u64,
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

/// `BISMUTH KERNEL TIMER clock=<name> lapic=<Hz> divide=16 asked=<Hz>
/// count=<n> ticks=<n> elapsed=<us>us stack=<bytes>`.
pub fn timer_line(report: &TimerReport) -> Line {
    let mut line = Line::new("BISMUTH KERNEL TIMER clock=");
    line.push(report.clock.name())
        .push(" lapic=")
        .push_decimal(report.rate)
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

/// `BISMUTH KERNEL TIMER ERROR: ` and what went wrong.
pub fn timer_error_line(error: TimerError) -> Line {
    let mut line = Line::new("BISMUTH KERNEL TIMER ERROR: ");
    match error {
        TimerError::HpetTable(_) => {
            line.push("the HPET table is refused");
        }
        TimerError::HpetBase(base) => {
            line.push("the HPET's base is zero, unaligned or wraps: ")
                .push_hex(base);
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
        TimerError::Elapsed(elapsed) => {
            line.push("the ticks took ")
                .push_decimal(elapsed)
                .push(" us, outside the tolerance");
        }
    }
    line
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
    fn the_hpet_base_must_be_set_aligned_and_not_wrap() {
        assert_eq!(check_hpet_base(0xFED0_0000), Ok(()));
        // The last: its 400h bytes end exactly at 2^64, which wraps.
        for bad in [0, 0xFED0_0010, 0xFFFF_FFFF_FFFF_FC00] {
            assert_eq!(check_hpet_base(bad), Err(TimerError::HpetBase(bad)));
        }
        // On a page boundary the registers cannot wrap: the last page's end
        // at 2^64 - 0xC00. Past 2^52, the device mapping refuses it.
        assert_eq!(check_hpet_base(0xFFFF_FFFF_FFFF_F000), Ok(()));
    }

    #[test]
    fn a_counter_read_in_halves_keeps_the_low_half_with_its_high_half() {
        assert_eq!(counter_from_halves(1, 5, 1, 9), 0x1_0000_0005);
        // The low half wrapped between the reads: the second pair.
        assert_eq!(counter_from_halves(1, 0xFFFF_FFFF, 2, 3), 0x2_0000_0003);
    }

    #[test]
    fn tallies_count_through_wraps() {
        let mut up = Tally::new(Counter::Up64, u64::MAX - 1);
        assert_eq!(up.advance(3), 5);
        let mut up32 = Tally::new(Counter::Up32, 0xFFFF_FFF0);
        assert_eq!(up32.advance(0x10), 0x20);
        assert_eq!(up32.advance(0x30), 0x40);
        let mut down = Tally::new(Counter::Down16, 5);
        assert_eq!(down.advance(1), 4);
        // Through the reload: 1, then 0 (65536), then down from 0xFFFF.
        assert_eq!(down.advance(0), 5);
        assert_eq!(down.advance(0xFFF0), 21);
        assert_eq!(down.advance(0xFFF0), 21);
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

    #[test]
    fn the_periodic_count_is_the_rate_over_the_rate_asked() {
        assert_eq!(periodic_count(62_500_000, 100), Ok(625_000));
        assert_eq!(periodic_count(1_000_000_150, 100), Ok(10_000_002));
        assert_eq!(periodic_count(49, 100), Err(TimerError::Rate(49)));
        assert_eq!(periodic_count(1 << 40, 100), Err(TimerError::Rate(1 << 40)));
    }

    #[test]
    fn the_ticks_are_held_to_their_time_within_the_tolerance() {
        assert_eq!(
            elapsed_bounds(10, 100),
            (100_000_000, 90_000_000, 110_000_000)
        );
        assert_eq!(check_elapsed(10, 100, 100_000_000), Ok(()));
        assert_eq!(check_elapsed(10, 100, 90_000_000), Ok(()));
        assert_eq!(check_elapsed(10, 100, 110_000_000), Ok(()));
        assert_eq!(
            check_elapsed(10, 100, 89_999_999),
            Err(TimerError::Elapsed(89_999))
        );
        assert_eq!(
            check_elapsed(10, 100, 110_000_001),
            Err(TimerError::Elapsed(110_000))
        );
        assert_eq!(first_tick_wait(100), 50_000_000);
        assert_eq!(ticks_wait(10, 100), 200_000_000);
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
            returned: 1,
        };
        assert_eq!(
            local_line(&report).as_str(),
            "BISMUTH KERNEL LAPIC id=0 msr=0xfee00900 spurious=0x1ff timer=0x10030 \
             lint0=0x10700 lint1=0x400 error=0x10031 esr=0x0 returned=1"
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
        assert_eq!(
            clock_line(Clock::Hpet(0xFED0_0000), 10_000_000, 64, true).as_str(),
            "BISMUTH KERNEL CLOCK hpet at=0xfed00000 period=10000000 bits=64 started=1"
        );
        assert_eq!(
            clock_line(Clock::Pit, 0, 0, false).as_str(),
            "BISMUTH KERNEL CLOCK pit channel=2"
        );
        let timer = TimerReport {
            clock: Clock::Hpet(0xFED0_0000),
            rate: 62_500_000,
            count: 625_000,
            ticks: 10,
            elapsed: 100_012_345,
            stack: 1234,
        };
        assert_eq!(
            timer_line(&timer).as_str(),
            "BISMUTH KERNEL TIMER clock=hpet lapic=62500000 divide=16 asked=100 count=625000 \
             ticks=10 elapsed=100012us stack=1234"
        );
        assert_eq!(
            timer_error_line(TimerError::NoTick(50_000)).as_str(),
            "BISMUTH KERNEL TIMER ERROR: no tick within 50000 us"
        );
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
