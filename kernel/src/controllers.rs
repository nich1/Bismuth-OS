//! The reads and writes that set up the interrupt controllers, the
//! reference clock and the local timer, in the order `docs/kernel.md` gives
//! ("The interrupt controllers", "Calibrating the timer"); what to write,
//! what must read back and every refusal are decided in `timing`, which
//! the development machine tests. The registers are reached only through
//! `device::Registers` and `port`; nothing here maps memory itself (the
//! caller lends a mapping function).
//!
//! Every wait is a counted loop (`timing::SPIN_LIMIT` turns at most), and
//! the waits on the timer are also bounded by reference-clock time, so a
//! timer that never fires or a clock that stops ends in an error line,
//! never a hang.

use bismuth_acpi::Madt;
use bismuth_apic::{Timer, TimerMode, Vector, io, legacy, local};
use bismuth_timers::{Rate, Rounding, hpet, pit};

use crate::device::Registers;
use crate::space::DeviceError;
use crate::timing::{
    self, Clock, Counter, InterruptError, IoController, LocalReport, Tally, TimerError, TimerReport,
};
use crate::{cpu, port, vectors};

/// Why a step failed.
pub enum Failure {
    /// The controllers.
    Interrupts(InterruptError),
    /// The clock or the timer.
    Timer(TimerError),
    /// A device mapping.
    Device(DeviceError),
}

impl From<InterruptError> for Failure {
    fn from(error: InterruptError) -> Failure {
        Failure::Interrupts(error)
    }
}

impl From<TimerError> for Failure {
    fn from(error: TimerError) -> Failure {
        Failure::Timer(error)
    }
}

impl From<DeviceError> for Failure {
    fn from(error: DeviceError) -> Failure {
        Failure::Device(error)
    }
}

/// Maps a device's physical range, as `device::map` does, for this module.
pub type MapDevice<'a> = dyn FnMut(u64, u64) -> Result<Registers, DeviceError> + 'a;

/// Moves the two legacy 8259 controllers to `timing::LEGACY_BASE` and masks
/// every line, with the writes `bismuth-apic` gives, then reads both masks
/// back (a read of the data port gives the mask, OCW1: 8259A data sheet,
/// "Operation Command Words"). Called only when the MADT says they are
/// there, with interrupts off.
pub fn mask_legacy() -> Result<(u8, u8), InterruptError> {
    let steps =
        legacy::setup(timing::LEGACY_BASE).map_err(|_| InterruptError::LegacyMasks(0, 0))?;
    for step in steps {
        // SAFETY: the MADT's `PCAT_COMPAT` flag says the two controllers
        // are at the ports every PC puts them, and these are the library's
        // initialisation words for them, in its order; they move their
        // vectors and mask every line, so they can deliver nothing.
        unsafe { port::write_u8(step.port, step.value) };
    }
    // SAFETY: reading a data port of an initialised 8259 gives its mask and
    // changes nothing.
    let masks = unsafe {
        (
            port::read_u8(legacy::PRIMARY_DATA),
            port::read_u8(legacy::SECONDARY_DATA),
        )
    };
    match masks {
        (0xFF, 0xFF) => Ok(masks),
        (primary, secondary) => Err(InterruptError::LegacyMasks(primary, secondary)),
    }
}

/// Writes the local register `offset`.
fn write(lapic: &Registers, offset: usize, value: u32) -> Result<(), DeviceError> {
    // SAFETY: `lapic` is the local interrupt controller's mapping, 4 KiB,
    // and every offset used here is one of its 32-bit registers (SDM vol.
    // 3A, "Local APIC Register Address Map"), written with a value
    // `timing` built for it; nothing else drives the controller.
    unsafe { lapic.write_u32(offset as u64, value) }
}

/// Reads the local register `offset`.
fn read(lapic: &Registers, offset: usize) -> Result<u32, DeviceError> {
    // SAFETY: as for `write`; reading these registers changes nothing (the
    // error status is read after the write that latches it, as the SDM
    // asks: "Error Handling").
    unsafe { lapic.read_u32(offset as u64) }
}

/// Sets up this processor's local interrupt controller, mapped at `lapic`,
/// at `tables` as the MADT `madt` gives it: `CPUID` must report one and
/// `IA32_APIC_BASE` must agree (`timing::check_apic_base`); then the
/// writes of `timing::local_writes` in order, each read back; then the
/// kernel's own `int 255` through the returning path. Interrupts are off.
pub fn local(lapic: &Registers, madt: &Madt, tables: u64) -> Result<LocalReport, Failure> {
    if !cpu::has_local_apic() {
        return Err(InterruptError::NoLocalApic.into());
    }
    let msr = cpu::apic_base();
    timing::check_apic_base(msr, tables)?;
    let id = timing::apic_id(read(lapic, local::ID)?);
    let lints = timing::lint_entries(madt, id)?;
    let writes = timing::local_writes(lints);
    for (offset, value) in writes {
        write(lapic, offset, value)?;
    }
    for (offset, value) in writes {
        let found = read(lapic, offset)?;
        if !timing::reads_back(offset, value, found) {
            return Err(InterruptError::ReadBack {
                offset: offset as u64,
                read: found,
            }
            .into());
        }
    }
    let status = read(lapic, local::ERROR_STATUS)?;
    if !vectors::check_return_path() {
        return Err(InterruptError::ReturnPath.into());
    }
    Ok(LocalReport {
        id,
        msr,
        spurious: read(lapic, local::SPURIOUS)?,
        timer: read(lapic, local::LVT_TIMER)?,
        lint0: read(lapic, local::LVT_LINT0)?,
        lint1: read(lapic, local::LVT_LINT1)?,
        error: read(lapic, local::LVT_ERROR)?,
        status,
        returned: vectors::spurious(),
    })
}

/// What one I/O interrupt controller holds once its inputs are masked.
pub struct IoReport {
    /// The controller as the MADT lists it.
    pub controller: IoController,
    /// Its version register's version.
    pub version: u8,
    /// Its inputs.
    pub inputs: u32,
    /// How many read back masked.
    pub masked: u32,
}

/// Maps the I/O controller `controller` with `map`, reads its version
/// through its select and window registers and masks every input, reading
/// each low half back (82093AA data sheet, "Register Description"). No
/// input is routed: nothing needs one yet.
pub fn io_controller(controller: IoController, map: &mut MapDevice) -> Result<IoReport, Failure> {
    let registers = map(controller.address, timing::IO_BYTES)?;
    let select = |index: u32| -> Result<(), DeviceError> {
        // SAFETY: offset 0 of an I/O controller is its select register,
        // 32 bits, which takes a register index; writing one only chooses
        // what the window reaches.
        unsafe { registers.write_u32(io::SELECT as u64, index) }
    };
    let window_read = |index: u32| -> Result<u32, DeviceError> {
        select(index)?;
        // SAFETY: offset 10h is the window onto the register just
        // selected; the registers read here (version, redirection entries)
        // change nothing when read.
        unsafe { registers.read_u32(io::WINDOW as u64) }
    };
    let window_write = |index: u32, value: u32| -> Result<(), DeviceError> {
        select(index)?;
        // SAFETY: the window onto a redirection entry's half, written with
        // the library's masked entry: the input is masked, so it can
        // deliver nothing.
        unsafe { registers.write_u32(io::WINDOW as u64, value) }
    };
    let version = bismuth_apic::IoVersion::read(window_read(io::VERSION)?);
    let inputs = timing::io_inputs(controller.address, version.max_redirection_entry)?;
    let mut masked = 0;
    for input in 0..inputs {
        let Some(writes) = timing::io_mask(input, version.max_redirection_entry) else {
            break;
        };
        for (index, value) in writes {
            window_write(index, value)?;
        }
        let [(low, _), _] = writes;
        if !timing::io_masked(window_read(low)?) {
            return Err(InterruptError::IoNotMasked {
                address: controller.address,
                input: u64::from(input),
            }
            .into());
        }
        masked += 1;
    }
    Ok(IoReport {
        controller,
        version: version.version,
        inputs,
        masked,
    })
}

/// Where the reference clock is read.
enum Source {
    /// The HPET's registers, and whether its counter is 64 bits wide.
    Hpet(Registers, bool),
    /// The interval timer's channel 2, in rate-generator mode.
    Pit,
}

/// The reference clock the local timer is measured against.
pub struct Reference {
    source: Source,
    /// Its rate.
    pub rate: Rate,
    /// How its counter moves.
    pub counter: Counter,
    /// Which it is.
    pub clock: Clock,
    /// The HPET's period, in femtoseconds, or 0.
    pub period: u32,
    /// Whether the kernel started the HPET's counter.
    pub started: bool,
}

impl Reference {
    /// The counter as it reads now.
    fn read(&self) -> u64 {
        match &self.source {
            Source::Hpet(registers, true) => {
                let half = |offset: usize| {
                    // SAFETY: offsets F0h and F4h are the two halves of the
                    // HPET's main counter (IA-PC HPET 1.0a, section 2.3,
                    // "Main Counter Value Register"), which a read changes
                    // in nothing. The specification lets 32-bit software
                    // read a 64-bit counter in halves ("Issues related to
                    // 64-bit Timers with 32-bit CPUs"); QEMU's answers
                    // 4-byte reads (`docs/kernel.md`, "Calibrating the
                    // timer").
                    unsafe { registers.read_u32(offset as u64) }.unwrap_or(0)
                };
                let low = hpet::MAIN_COUNTER;
                let high = low + 4;
                let first = half(high);
                let lower = half(low);
                let second = half(high);
                let again = if first == second { lower } else { half(low) };
                timing::counter_from_halves(first, lower, second, again)
            }
            Source::Hpet(registers, false) => {
                // SAFETY: as above, the low half alone of a 32-bit counter.
                u64::from(unsafe { registers.read_u32(hpet::MAIN_COUNTER as u64) }.unwrap_or(0))
            }
            Source::Pit => {
                let latch = pit::Command::Latch(pit::Channel::Two).encode();
                // SAFETY: the counter latch command for channel 2, then its
                // two bytes, low first (82C54 data sheet, "Counter Latch
                // Command"): it freezes the count for the reads and changes
                // nothing else; channel 2 drives only the speaker, which
                // the gate's setting leaves off.
                unsafe {
                    port::write_u8(pit::COMMAND, latch);
                    let low = port::read_u8(pit::CHANNEL_2);
                    let high = port::read_u8(pit::CHANNEL_2);
                    u64::from(pit::count(low, high))
                }
            }
        }
    }

    /// Reads the clock until it moves, at most `timing::ADVANCE_READS`
    /// times.
    fn check_moves(&self) -> Result<(), TimerError> {
        let first = self.read();
        for _ in 0..timing::ADVANCE_READS {
            if self.read() != first {
                return Ok(());
            }
            cpu::spin_hint();
        }
        Err(TimerError::Stopped(timing::ADVANCE_READS))
    }

    /// Waits, a counted loop, until `done` says so or `limit` reference
    /// ticks have gone by on `tally`, and returns the ticks by then and
    /// whether `done` said so.
    fn wait(
        &self,
        tally: &mut Tally,
        limit: u64,
        mut done: impl FnMut() -> bool,
    ) -> Result<(u64, bool), TimerError> {
        for _ in 0..timing::SPIN_LIMIT {
            let now = tally.advance(self.read());
            if done() {
                return Ok((now, true));
            }
            if now >= limit {
                return Ok((now, false));
            }
            cpu::spin_hint();
        }
        Err(TimerError::SpinLimit(timing::SPIN_LIMIT))
    }
}

/// The reference clock: the HPET the ACPI table `table` (at `at`)
/// describes, mapped with `map`, its base and period checked and its
/// counter started if the firmware left it halted; or, with no HPET table,
/// the interval timer's channel 2, set counting. Either must then be seen
/// to move.
pub fn reference(hpet_table: Option<&[u8]>, map: &mut MapDevice) -> Result<Reference, Failure> {
    let reference = match hpet_table {
        Some(bytes) => {
            let table = hpet::Description::read(bytes).map_err(TimerError::HpetTable)?;
            timing::check_hpet_base(table.base())?;
            let registers = map(table.base(), hpet::REGISTERS_SIZE as u64)?;
            let half = |offset: usize| -> Result<u32, DeviceError> {
                // SAFETY: the capabilities (0h, 4h) and configuration (10h)
                // registers of the HPET (IA-PC HPET 1.0a, section 2.3),
                // which a read changes in nothing.
                unsafe { registers.read_u32(offset as u64) }
            };
            let capabilities = u64::from(half(hpet::CAPABILITIES + 4)?) << 32
                | u64::from(half(hpet::CAPABILITIES)?);
            let read = hpet::Capabilities::read(capabilities)
                .map_err(|_| TimerError::HpetPeriod(capabilities))?;
            let rate =
                hpet::period_rate(read.period).map_err(|_| TimerError::HpetPeriod(capabilities))?;
            let configuration = u64::from(half(hpet::CONFIGURATION)?);
            let mut was = hpet::Configuration::decode(configuration);
            let started = !was.enabled;
            if started {
                // The counter is halted, so it may be written: it is not,
                // since only differences are used. Setting ENABLE_CNF starts
                // it; every input a timer could interrupt on is masked.
                was.enabled = true;
                let value = was.apply(configuration) as u32;
                // SAFETY: the low half of the general configuration
                // register, with ENABLE_CNF set and LEG_RT_CNF and the
                // reserved bits as read: it starts the main counter.
                unsafe { registers.write_u32(hpet::CONFIGURATION as u64, value) }?;
            }
            let counter = if read.counter_64bit {
                Counter::Up64
            } else {
                Counter::Up32
            };
            Reference {
                clock: Clock::Hpet(table.base()),
                source: Source::Hpet(registers, read.counter_64bit),
                rate,
                counter,
                period: read.period,
                started,
            }
        }
        None => {
            start_pit();
            Reference {
                source: Source::Pit,
                rate: pit::RATE,
                counter: Counter::Down16,
                clock: Clock::Pit,
                period: 0,
                started: false,
            }
        }
    };
    reference.check_moves()?;
    Ok(reference)
}

/// Sets the interval timer's channel 2 counting down from 65536 over and
/// over, in rate-generator mode, in the order gate off, command, count,
/// gate on, with the speaker off (`bismuth-timers`, `pit`).
fn start_pit() {
    let program = pit::Command::Program {
        channel: pit::Channel::Two,
        access: pit::Access::LowThenHigh,
        mode: pit::Mode::RateGenerator,
    }
    .encode();
    // SAFETY: port 61h's gate and speaker bits, written as the library
    // gives them from the value read (the other bits it keeps are the
    // non-maskable interrupt enables, as read); then channel 2's command
    // and its count of 0 (65536), low byte then high; then the gate on.
    // Channel 2 drives only the speaker, kept off.
    unsafe {
        let control = port::read_u8(pit::SYSTEM_CONTROL);
        port::write_u8(pit::SYSTEM_CONTROL, pit::gate_off(control));
        port::write_u8(pit::COMMAND, program);
        port::write_u8(pit::CHANNEL_2, 0);
        port::write_u8(pit::CHANNEL_2, 0);
        port::write_u8(pit::SYSTEM_CONTROL, pit::gate_on(control));
    }
}

/// Measures the local timer, left one-shot and masked by [`local`],
/// against `reference`, then lets `timing::TICKS` periodic ticks arrive at
/// `timing::ASKED_HZ` with interrupts on, turns them off and stops the
/// timer, and checks the ticks' time. With `masked` the timer's entry is
/// left masked for the ticks, for the boot test of the bounded wait.
pub fn calibrate_and_tick(
    lapic: &Registers,
    reference: &Reference,
    masked: bool,
) -> Result<TimerReport, Failure> {
    let stretch = timing::calibration_ticks(reference.rate)?;
    let mut tally = Tally::new(reference.counter, reference.read());
    write(lapic, local::TIMER_INITIAL_COUNT, timing::CALIBRATION_COUNT)?;
    let start_after = tally.advance(reference.read());
    let (end_before, _) = reference.wait(&mut tally, stretch, || false)?;
    let current = read(lapic, local::TIMER_CURRENT_COUNT)?;
    let end_after = tally.advance(reference.read());
    write(lapic, local::TIMER_INITIAL_COUNT, 0)?;
    let ticks = timing::between_middles(start_after, end_before, end_after);
    let rate = timing::calibrated_rate(current, ticks, reference.rate)?;
    let count = timing::periodic_count(rate, timing::ASKED_HZ)?;

    // SAFETY: `lapic` is this processor's local controller's mapping.
    unsafe { vectors::arm_end_of_interrupt(lapic) }?;
    let entry = Timer {
        vector: Vector::new(timing::TIMER_VECTOR).unwrap_or(Vector::SPURIOUS),
        mode: TimerMode::Periodic,
        masked,
    };
    write(lapic, local::LVT_TIMER, entry.encode())?;
    write(lapic, local::TIMER_INITIAL_COUNT, count)?;
    let ticked = tick(reference);
    // Off again whatever happened, and the timer stopped, before anything
    // is reported.
    cpu::disable_interrupts();
    stop(lapic)?;
    let (ticks, elapsed) = ticked?;
    timing::check_elapsed(ticks, timing::ASKED_HZ, elapsed)?;
    Ok(TimerReport {
        clock: reference.clock,
        rate,
        count,
        ticks,
        elapsed,
        stack: 0,
    })
}

/// With the periodic timer started: interrupts on, the first tick awaited
/// for at most `timing::first_tick_wait`, then `timing::TICKS` more for at
/// most `timing::ticks_wait`. Returns the ticks counted from the first and
/// their time in nanoseconds by the reference clock. Interrupts are left
/// on; the caller turns them off.
fn tick(reference: &Reference) -> Result<(u64, u64), TimerError> {
    let to_ticks = |ns: u64| {
        reference
            .rate
            .to_ticks(ns, Rounding::Up)
            .unwrap_or(u64::MAX)
    };
    let first_wait = timing::first_tick_wait(timing::ASKED_HZ);
    let all_wait = timing::ticks_wait(timing::TICKS, timing::ASKED_HZ);
    let mut tally = Tally::new(reference.counter, reference.read());
    let before = vectors::ticks();
    // SAFETY: every gate leads to a stub that is safe to enter at any
    // instruction (the returning ones restore what they change; the others
    // report and stop), and the only maskable source that can deliver is
    // the local timer, on its vector, whose handler touches only atomics
    // and the end-of-interrupt register armed above. The legacy
    // controllers, the I/O controllers' inputs, LINT0 and the error entry
    // are masked.
    unsafe { cpu::enable_interrupts() };
    let (first_at, came) = reference.wait(&mut tally, to_ticks(first_wait), || {
        vectors::ticks() > before
    })?;
    if !came {
        return Err(TimerError::NoTick(first_wait / 1000));
    }
    let first = vectors::ticks();
    let (last_at, came) = reference.wait(
        &mut tally,
        first_at.saturating_add(to_ticks(all_wait)),
        || vectors::ticks() >= first + timing::TICKS,
    )?;
    let ticks = vectors::ticks() - first;
    if !came {
        return Err(TimerError::MissingTicks(ticks));
    }
    let elapsed = reference
        .rate
        .to_nanoseconds(last_at - first_at, Rounding::Nearest)
        .unwrap_or(u64::MAX);
    Ok((ticks, elapsed))
}

/// Masks the timer's entry and stops it.
fn stop(lapic: &Registers) -> Result<(), DeviceError> {
    let entry = Timer {
        vector: Vector::new(timing::TIMER_VECTOR).unwrap_or(Vector::SPURIOUS),
        mode: TimerMode::OneShot,
        masked: true,
    };
    write(lapic, local::LVT_TIMER, entry.encode())?;
    write(lapic, local::TIMER_INITIAL_COUNT, 0)
}

/// Starts the periodic timer again with `count` and turns interrupts on,
/// for the boot test's fault taken with interrupts on.
pub fn leave_running(lapic: &Registers, count: u32) -> Result<(), DeviceError> {
    let entry = Timer {
        vector: Vector::new(timing::TIMER_VECTOR).unwrap_or(Vector::SPURIOUS),
        mode: TimerMode::Periodic,
        masked: false,
    };
    write(lapic, local::LVT_TIMER, entry.encode())?;
    write(lapic, local::TIMER_INITIAL_COUNT, count)?;
    // SAFETY: as in `tick`: the timer's handler is armed and every other
    // maskable source is masked.
    unsafe { cpu::enable_interrupts() };
    Ok(())
}
