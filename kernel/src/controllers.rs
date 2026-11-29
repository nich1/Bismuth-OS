//! The reads and writes that set up the interrupt controllers, the
//! reference clock and the local timer, in the order `docs/kernel.md` gives
//! ("The interrupt controllers", "Calibrating the timer"); what to write,
//! what must read back, how a wait and the ticks are counted and every
//! refusal are decided in `timing`, which the development machine tests.
//! The registers are reached only through `device::Registers` and `port`;
//! nothing here maps memory itself (the caller lends a mapping function).
//!
//! Every wait is a counted loop (`timing::turn_limit` turns at most) that
//! reads the reference clock each turn, refusing a clock that goes
//! backwards or reads the same `timing::STALL_READS` times in a row; the
//! waits on the timer are also bounded by reference-clock time, so a timer
//! that never fires or a clock that stops ends in its own error line, never
//! a hang.
//!
//! The functions that reach a device through a mapping or address the
//! caller hands them (`local`, `io_controller`, `reference`,
//! `calibrate_and_tick`, `leave_running`, and the private `write`, `read`,
//! `check_idle`, `hpet_reference`, `measure` and `stop`) are `unsafe fn`:
//! each rests on being handed the right device, which only the caller,
//! reading the ACPI tables and mapping what they name, can know. The rest
//! are safe functions. `mask_legacy` and `start_pit` write only ports every
//! PC fixes (the two 8259s, the interval timer, port 61h), so they need no
//! device from the caller; they rely on being called as the boot order in
//! `docs/kernel.md` gives (`mask_legacy` only when the MADT says the 8259s
//! are there, with interrupts off), which their `unsafe` blocks state.
//! `Reference::read` and `compare` read a `Reference`, whose HPET mapping
//! can come only from `reference` under its contract (its source is
//! private to this module), or the interval timer's fixed ports.

use bismuth_acpi::Madt;
use bismuth_apic::{Timer, TimerMode, Vector, io, legacy, local};
use bismuth_timers::{Rate, Rounding, hpet, pit};

use crate::device::Registers;
use crate::space::DeviceError;
use crate::timing::{
    self, Clock, ClockCheck, ClockReport, Counter, InterruptError, IoController, LocalReport,
    Measurement, Tally, TimerError, TimerReport,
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
///
/// # Safety
///
/// `lapic` must be the mapping of this processor's local interrupt
/// controller's registers, 4 KiB, in xAPIC mode, and `offset` one of its
/// 32-bit registers that takes `value` with no effect the caller has not
/// accounted for; nothing else may drive the controller meanwhile.
unsafe fn write(lapic: &Registers, offset: usize, value: u32) -> Result<(), DeviceError> {
    // SAFETY: by the contract: `lapic` is the local interrupt controller's
    // mapping, and `offset` one of its 32-bit registers (SDM vol. 3A,
    // "Local APIC Register Address Map"), written with a value `timing`
    // built for it.
    unsafe { lapic.write_u32(offset as u64, value) }
}

/// Reads the local register `offset`.
///
/// # Safety
///
/// As for [`write`]; reading the register must change nothing.
unsafe fn read(lapic: &Registers, offset: usize) -> Result<u32, DeviceError> {
    // SAFETY: by the contract; the registers read here change nothing when
    // read (the error status is read after the write that latches it, as
    // the SDM asks: "Error Handling").
    unsafe { lapic.read_u32(offset as u64) }
}

/// Sets up this processor's local interrupt controller, mapped at `lapic`,
/// at `tables` as the MADT `madt` gives it: `CPUID` must report one and
/// `IA32_APIC_BASE` must agree (`timing::check_apic_base`); then the
/// writes of `timing::local_writes` in order, each read back; then each of
/// the other entries its version register says it has
/// (`timing::other_entries`) masked and read back; then the kernel's own
/// `int 255` through the returning path.
///
/// # Safety
///
/// `lapic` must be the uncached mapping of the local interrupt controller's
/// 4 KiB of registers at `tables`, the address the ACPI tables give, which
/// the check of `IA32_APIC_BASE` confirms is this processor's before any
/// register is written. Interrupts must be off, the interrupt table loaded
/// with every gate (`takeover`), and nothing else may drive the
/// controller.
pub unsafe fn local(lapic: &Registers, madt: &Madt, tables: u64) -> Result<LocalReport, Failure> {
    if !cpu::has_local_apic() {
        return Err(InterruptError::NoLocalApic.into());
    }
    let msr = cpu::apic_base();
    timing::check_apic_base(msr, tables)?;
    // SAFETY: (this and every `read` and `write` below) by the contract
    // `lapic` maps this processor's controller, as `check_apic_base` just
    // found; each offset is a register `timing` names, read or written as
    // it says.
    let id = unsafe { read(lapic, local::ID) }?;
    let id = timing::apic_id(id);
    let lints = timing::lint_entries(madt, id)?;
    let writes = timing::local_writes(lints);
    for (offset, value) in writes {
        // SAFETY: as above.
        unsafe { write(lapic, offset, value) }?;
    }
    for (offset, value) in writes {
        // SAFETY: as above.
        let found = unsafe { read(lapic, offset) }?;
        if !timing::reads_back(offset, value, found) {
            return Err(InterruptError::ReadBack {
                offset: offset as u64,
                read: found,
            }
            .into());
        }
    }
    // SAFETY: as above: the version register, read-only.
    let version = unsafe { read(lapic, local::VERSION) }?;
    let mut others = 0;
    for offset in timing::other_entries(version).into_iter().flatten() {
        // SAFETY: as above: an entry the version register says exists,
        // written with its own value and the mask bit, so it delivers
        // nothing.
        let value = timing::masked_entry(unsafe { read(lapic, offset) }?);
        // SAFETY: as above.
        unsafe { write(lapic, offset, value) }?;
        // SAFETY: as above.
        let found = unsafe { read(lapic, offset) }?;
        if !timing::reads_back(offset, value, found) {
            return Err(InterruptError::ReadBack {
                offset: offset as u64,
                read: found,
            }
            .into());
        }
        others += 1;
    }
    // SAFETY: as above.
    let status = unsafe { read(lapic, local::ERROR_STATUS) }?;
    if !vectors::check_return_path() {
        return Err(InterruptError::ReturnPath.into());
    }
    // SAFETY: as above, for each of the reads.
    let report = unsafe {
        LocalReport {
            id,
            msr,
            spurious: read(lapic, local::SPURIOUS)?,
            timer: read(lapic, local::LVT_TIMER)?,
            lint0: read(lapic, local::LVT_LINT0)?,
            lint1: read(lapic, local::LVT_LINT1)?,
            error: read(lapic, local::LVT_ERROR)?,
            status,
            others,
            returned: vectors::spurious(),
        }
    };
    Ok(report)
}

/// Refuses any vector in service or requested at the local controller
/// (`timing::check_idle`), reading its in-service and request registers.
///
/// # Safety
///
/// As for [`write`].
unsafe fn check_idle(lapic: &Registers) -> Result<(), Failure> {
    let mut in_service = [0u32; 8];
    let mut requested = [0u32; 8];
    for (word, (service, request)) in (0..).zip(in_service.iter_mut().zip(&mut requested)) {
        let at = word * timing::WORD_STRIDE;
        // SAFETY: by the contract; the in-service and request registers
        // are read-only, and reading them changes nothing.
        unsafe {
            *service = read(lapic, timing::IN_SERVICE + at)?;
            *request = read(lapic, timing::REQUESTED + at)?;
        }
    }
    Ok(timing::check_idle(in_service, requested)?)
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
///
/// # Safety
///
/// `controller.address` must be the physical address of an I/O interrupt
/// controller's registers, as the MADT lists it, and `map` must map a
/// physical range as uncached device memory and return its registers, as
/// `device::map` does. Nothing else may drive the controller.
pub unsafe fn io_controller(
    controller: IoController,
    map: &mut MapDevice,
) -> Result<IoReport, Failure> {
    let registers = map(controller.address, timing::IO_BYTES)?;
    let select = |index: u32| -> Result<(), DeviceError> {
        // SAFETY: by the contract, offset 0 of the mapping is the
        // controller's select register, 32 bits, which takes a register
        // index; writing one only chooses what the window reaches.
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
    /// How many timers the HPET has, each with its interrupt turned off.
    pub timers: u8,
    /// The HPET's comparison with the interval timer, if there was one.
    pub check: Option<ClockCheck>,
    /// Why the HPET table the ACPI reading kept is not used (its base), if
    /// it is not, so that the interval timer is used instead.
    pub fallback: Option<TimerError>,
}

/// The bytes of the HPET the kernel maps: its general registers and the
/// registers of as many as 32 timers, at 100h + 20h × N (the library's
/// `Timer` offsets), so to 500h, past the 400h of `hpet::REGISTERS_SIZE`
/// that 24 timers fill; still inside the 4 KiB page its base starts.
const HPET_BYTES: u64 = 0x500;

impl Reference {
    /// The interval timer's channel 2, as [`start_pit`] leaves it.
    fn pit() -> Reference {
        Reference {
            source: Source::Pit,
            rate: pit::RATE,
            counter: Counter::Down16,
            clock: Clock::Pit,
            period: 0,
            started: false,
            timers: 0,
            check: None,
            fallback: None,
        }
    }

    /// What the clock line says of it.
    pub fn report(&self) -> ClockReport {
        ClockReport {
            clock: self.clock,
            period: self.period,
            bits: match self.counter {
                Counter::Up64 => 64,
                Counter::Up32 => 32,
                Counter::Down16 => 16,
            },
            started: self.started,
            timers: self.timers,
            check: self.check,
        }
    }

    /// The counter as it reads now.
    fn read(&self) -> u64 {
        self.source.read()
    }

    /// What a later wait needs of the clock, kept once the timer is
    /// calibrated: where it is read, its rate and how its counter moves,
    /// without the rest, so that `kernel_main` holds little. Taken through
    /// a borrow, the interval timer left in its place, rather than by
    /// value, which in the kernel's debug build copies the whole
    /// reference onto `start_timer`'s frame, the `TIMER` line's figure.
    /// The reference is not to be read after.
    pub fn keep(&mut self) -> Timekeeper {
        Timekeeper {
            source: core::mem::replace(&mut self.source, Source::Pit),
            rate: self.rate,
            counter: self.counter,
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

    /// Waits, a counted loop, until `limit` reference ticks have gone by on
    /// `tally` (`timing::wait`), and returns the ticks by then.
    fn wait(&self, tally: &mut Tally, limit: u64) -> Result<u64, TimerError> {
        let (now, _) = timing::wait(
            tally,
            limit,
            timing::turn_limit(timing::CALIBRATION_NS),
            || self.read(),
            || None::<()>,
            cpu::spin_hint,
        )?;
        Ok(now)
    }
}

/// The reference clock as [`Reference::keep`] keeps it for later waits:
/// the NVMe controller's reset times its wait with it
/// (`kernel/src/storage.rs`). Its readings must be taken close enough
/// together that the counter cannot turn over between two, as for every
/// wait: the interval timer's less than 54.9 ms apart.
pub struct Timekeeper {
    source: Source,
    /// Its rate.
    pub rate: Rate,
    /// How its counter moves.
    pub counter: Counter,
}

impl Timekeeper {
    /// The counter as it reads now.
    pub fn read(&self) -> u64 {
        self.source.read()
    }
}

impl Source {
    /// The counter as it reads now.
    fn read(&self) -> u64 {
        match self {
            Source::Hpet(registers, true) => {
                let half = |offset: usize| {
                    // SAFETY: offsets F0h and F4h are the two halves of the
                    // HPET's main counter (IA-PC HPET 1.0a, section 2.3,
                    // "Main Counter Value Register"), which a read changes
                    // in nothing. The specification lets 32-bit software
                    // read a 64-bit counter in halves ("Issues related to
                    // 64-bit Timers with 32-bit CPUs"); QEMU's answers
                    // 4-byte reads (`docs/kernel.md`, "Calibrating the
                    // timer"). A refused read gives 0, which the tally
                    // refuses as a clock gone backwards.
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
}

/// The reference clock: the HPET the ACPI table `hpet_table` describes,
/// mapped with `map`, its timers' interrupts turned off, its period
/// checked and its counter started if the firmware left it halted, then
/// checked against the interval timer if that moves; or, with no HPET
/// table the ACPI reading accepted, or one whose base is zero or unaligned
/// (said in `fallback`), the interval timer's channel 2, set counting.
/// Either must then be seen to move.
///
/// # Safety
///
/// `hpet_table`, if given, must be the firmware's HPET table, so that the
/// base it gives, once checked, is the HPET's registers; `map` must map a
/// physical range as uncached device memory and return its registers, as
/// `device::map` does. The interval timer's channel 2 and port 61h must
/// belong to nothing else (they drive only the speaker), and nothing else
/// may drive the HPET. Interrupts must be off.
pub unsafe fn reference(
    hpet_table: Option<&hpet::Description>,
    map: &mut MapDevice,
) -> Result<Reference, Failure> {
    let (base, fallback) = match hpet_table.map(timing::hpet_base) {
        Some(Ok(base)) => (Some(base), None),
        Some(Err(error)) => (None, Some(error)),
        None => (None, None),
    };
    let mut reference = match base {
        // SAFETY: by the contract, `base` comes from the firmware's HPET
        // table, checked, and `map` maps device memory.
        Some(base) => unsafe { hpet_reference(base, map) }?,
        None => {
            start_pit();
            Reference::pit()
        }
    };
    reference.fallback = fallback;
    reference.check_moves()?;
    if let Source::Hpet(..) = reference.source {
        reference.check = compare(&reference)?;
    }
    Ok(reference)
}

/// The HPET at `base`: mapped with `map`, its capabilities read and its
/// period checked, every timer's interrupt turned off, and its counter
/// started if it was halted.
///
/// # Safety
///
/// `base` must be the physical address of the HPET's registers, and `map`
/// as for [`reference`]; nothing else may drive the HPET.
unsafe fn hpet_reference(base: u64, map: &mut MapDevice) -> Result<Reference, Failure> {
    let registers = map(base, HPET_BYTES)?;
    let half = |offset: usize| -> Result<u32, DeviceError> {
        // SAFETY: by the contract, the mapping is the HPET's; the offsets
        // read here are its capabilities (0h, 4h) and configuration (10h)
        // registers and its timers' configuration and capability registers
        // (IA-PC HPET 1.0a, section 2.3), which a read changes in nothing.
        unsafe { registers.read_u32(offset as u64) }
    };
    let whole = |offset: usize| -> Result<u64, DeviceError> {
        Ok(u64::from(half(offset + 4)?) << 32 | u64::from(half(offset)?))
    };
    let capabilities = whole(hpet::CAPABILITIES)?;
    let read =
        hpet::Capabilities::read(capabilities).map_err(|_| TimerError::HpetPeriod(capabilities))?;
    let rate = hpet::period_rate(read.period).map_err(|_| TimerError::HpetPeriod(capabilities))?;
    // Every timer's interrupt off before the counter can run, so that none
    // the firmware left enabled can fire: a timer set for message delivery
    // reaches the processor without passing an I/O controller input.
    for number in 0..read.timers() {
        let timer = read
            .timer(number)
            .map_err(|_| TimerError::HpetTimerOn(number))?;
        let at = timer.configuration();
        let value = timing::hpet_timer_off(whole(at)?);
        // SAFETY: the low half of the timer's configuration and capability
        // register, which holds every writable bit, written with what was
        // read but the interrupt enable: it only stops the timer
        // interrupting.
        unsafe { registers.write_u32(at as u64, value as u32) }?;
        if !timing::hpet_timer_is_off(u64::from(half(at)?)) {
            return Err(TimerError::HpetTimerOn(number).into());
        }
    }
    let configuration = u64::from(half(hpet::CONFIGURATION)?);
    let mut was = hpet::Configuration::decode(configuration);
    let started = !was.enabled;
    if started {
        // The counter is halted, so it may be written: it is not, since
        // only differences are used. Setting ENABLE_CNF starts it; no timer
        // can interrupt, each one's enable being clear.
        was.enabled = true;
        let value = was.apply(configuration) as u32;
        // SAFETY: the low half of the general configuration register, with
        // ENABLE_CNF set and LEG_RT_CNF and the reserved bits as read: it
        // starts the main counter.
        unsafe { registers.write_u32(hpet::CONFIGURATION as u64, value) }?;
    }
    let counter = if read.counter_64bit {
        Counter::Up64
    } else {
        Counter::Up32
    };
    Ok(Reference {
        clock: Clock::Hpet(base),
        source: Source::Hpet(registers, read.counter_64bit),
        rate,
        counter,
        period: read.period,
        started,
        timers: read.timers(),
        check: None,
        fallback: None,
    })
}

/// Counts the interval timer's channel 2 against the HPET `hpet` over
/// `timing::CHECK_NS` of the HPET, each of its readings bracketed by two of
/// the HPET's, up to `timing::CHECK_ATTEMPTS` times until they agree
/// (`timing::check_clocks`). `None` if the interval timer does not move:
/// there is nothing to check against.
fn compare(hpet: &Reference) -> Result<Option<ClockCheck>, TimerError> {
    start_pit();
    let pit = Reference::pit();
    if pit.check_moves().is_err() {
        return Ok(None);
    }
    let stretch = hpet
        .rate
        .to_ticks(timing::CHECK_NS, Rounding::Up)
        .map_err(|_| TimerError::Rate(0))?;
    let turns = timing::turn_limit(timing::CHECK_NS);
    let mut last = TimerError::SpinLimit(turns);
    for attempt in 1..=timing::CHECK_ATTEMPTS {
        let mut hpet_tally = Tally::new(hpet.counter, hpet.read());
        let mut pit_tally = Tally::new(pit.counter, pit.read());
        let start_after = hpet_tally.advance(hpet.read())?;
        let target = start_after.saturating_add(stretch);
        let mut found = None;
        for _ in 0..turns {
            let before = hpet_tally.advance(hpet.read())?;
            let pit_ticks = pit_tally.advance(pit.read())?;
            let after = hpet_tally.advance(hpet.read())?;
            if before >= target {
                found = Some((before - start_after, after, pit_ticks));
                break;
            }
            cpu::spin_hint();
        }
        let (low, high, pit_ticks) = found.ok_or(TimerError::SpinLimit(turns))?;
        match timing::check_clocks(hpet.rate, low, high, pit_ticks, attempt) {
            Ok(check) => return Ok(Some(check)),
            Err(error) => last = error,
        }
    }
    Err(last)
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

/// Refuses any vector in service or requested at the local controller,
/// then measures the local timer, left one-shot and masked by [`local`],
/// against `reference` ([`measure`]) until two measurements agree or there
/// are `timing::MEASUREMENTS` (`timing::settle`), then lets `timing::TICKS` periodic ticks arrive at
/// `timing::ASKED_HZ` with interrupts on (`timing::count_ticks`), takes one
/// more with every register holding a known value
/// (`vectors::check_tick_return`), turns interrupts off and stops the
/// timer, and checks the ticks were not early. With `masked` the timer's
/// entry is left masked for the ticks, for the boot test of the bounded
/// wait.
///
/// # Safety
///
/// `lapic` must be the mapping [`local`] set up, after it succeeded, and
/// `reference` the clock [`reference`] gave. Interrupts must be off, and
/// every maskable source but the local timer masked: the legacy
/// controllers, every I/O controller input ([`io_controller`]), LINT0, the
/// error entry and the other entries ([`local`]), and the HPET's timers
/// ([`reference`]); each gate must lead to its stub (`takeover`).
pub unsafe fn calibrate_and_tick(
    lapic: &Registers,
    reference: &Reference,
    masked: bool,
) -> Result<TimerReport, Failure> {
    // SAFETY: (this and every `read` and `write` below) by the contract
    // `lapic` is this processor's local controller, set up, and each
    // offset is a register `timing` names.
    let idle = unsafe { check_idle(lapic) };
    idle?;
    // Up to `timing::MEASUREMENTS`, until two agree (`timing::settle`).
    let mut taken = [Measurement::default(); timing::MEASUREMENTS];
    let mut settled = None;
    for number in 0..taken.len() {
        // SAFETY: as above.
        let measured = unsafe { measure(lapic, reference) }?;
        if let Some(slot) = taken.get_mut(number) {
            *slot = measured;
        }
        settled = timing::settle(taken.get(..=number).unwrap_or_default());
        if settled.is_some_and(|calibration| calibration.agreed) {
            break;
        }
    }
    let calibration = settled.ok_or(TimerError::ZeroCount)?;
    let count = timing::periodic_count(calibration.rate, timing::ASKED_HZ)?;

    // SAFETY: `lapic` is this processor's local controller's mapping.
    unsafe { vectors::arm_end_of_interrupt(lapic) }?;
    let entry = Timer {
        vector: Vector::new(timing::TIMER_VECTOR).unwrap_or(Vector::SPURIOUS),
        mode: TimerMode::Periodic,
        masked,
    };
    // SAFETY: as above.
    unsafe { write(lapic, local::LVT_TIMER, entry.encode()) }?;
    // SAFETY: as above.
    unsafe { write(lapic, local::TIMER_INITIAL_COUNT, count) }?;
    // SAFETY: every gate leads to a stub that is safe to enter at any
    // instruction (the returning ones restore what they change; the others
    // report and stop), and by the contract the only maskable source that
    // can deliver is the local timer, on its vector, whose handler touches
    // only atomics and the end-of-interrupt register armed above; nothing
    // was in service or requested.
    unsafe { cpu::enable_interrupts() };
    let ticked = timing::count_ticks(
        reference.rate,
        reference.counter,
        || reference.read(),
        vectors::ticks,
        cpu::spin_hint,
    );
    // Only once the ticks came, so the timer is known to fire and `hlt`
    // is woken.
    let returned = ticked.is_ok() && vectors::check_tick_return();
    // Off again whatever happened, and the timer stopped, before anything
    // is reported.
    cpu::disable_interrupts();
    // SAFETY: as above.
    unsafe { stop(lapic) }?;
    let (ticks, elapsed) = ticked?;
    if !returned {
        return Err(InterruptError::ReturnPathTick.into());
    }
    timing::check_elapsed(ticks, timing::ASKED_HZ, elapsed)?;
    Ok(TimerReport {
        clock: reference.clock,
        calibration,
        count,
        ticks,
        elapsed,
        stack: 0,
    })
}

/// One measurement of the local timer, left one-shot and masked, against
/// `reference` (`timing::measurement`): reads the reference, writes the
/// initial count `timing::CALIBRATION_COUNT`, which starts the count, and
/// reads the reference again; waits `timing::CALIBRATION_NS` of it, a
/// counted wait; reads the reference, the current count and the reference
/// again; and stops the timer.
///
/// # Safety
///
/// As for [`calibrate_and_tick`].
unsafe fn measure(lapic: &Registers, reference: &Reference) -> Result<Measurement, Failure> {
    let stretch = timing::calibration_ticks(reference.rate)?;
    let mut tally = Tally::new(reference.counter, reference.read());
    // SAFETY: (this and every `read` and `write` below) by the contract
    // `lapic` is this processor's local controller, set up, and each
    // offset is a register `timing` names.
    unsafe { write(lapic, local::TIMER_INITIAL_COUNT, timing::CALIBRATION_COUNT) }?;
    let start_after = tally.advance(reference.read())?;
    let end_before = reference.wait(&mut tally, stretch)?;
    // SAFETY: as above.
    let current = unsafe { read(lapic, local::TIMER_CURRENT_COUNT) }?;
    let end_after = tally.advance(reference.read())?;
    // SAFETY: as above.
    unsafe { write(lapic, local::TIMER_INITIAL_COUNT, 0) }?;
    Ok(timing::measurement(
        current,
        start_after,
        end_before,
        end_after,
        reference.rate,
    )?)
}

/// Masks the timer's entry and stops it.
///
/// # Safety
///
/// As for [`write`].
unsafe fn stop(lapic: &Registers) -> Result<(), DeviceError> {
    let entry = Timer {
        vector: Vector::new(timing::TIMER_VECTOR).unwrap_or(Vector::SPURIOUS),
        mode: TimerMode::OneShot,
        masked: true,
    };
    // SAFETY: by the contract: the timer's entry, masked, then its initial
    // count 0, which stops it.
    unsafe {
        write(lapic, local::LVT_TIMER, entry.encode())?;
        write(lapic, local::TIMER_INITIAL_COUNT, 0)
    }
}

/// Starts the periodic timer again with `count` and turns interrupts on,
/// for the boot test's fault taken with interrupts on.
///
/// # Safety
///
/// As for [`calibrate_and_tick`], after it succeeded: `lapic` is the
/// controller it ticked, with the end-of-interrupt register armed, and
/// every other maskable source is still masked.
pub unsafe fn leave_running(lapic: &Registers, count: u32) -> Result<(), DeviceError> {
    let entry = Timer {
        vector: Vector::new(timing::TIMER_VECTOR).unwrap_or(Vector::SPURIOUS),
        mode: TimerMode::Periodic,
        masked: false,
    };
    // SAFETY: by the contract, the timer's entry and initial count.
    unsafe {
        write(lapic, local::LVT_TIMER, entry.encode())?;
        write(lapic, local::TIMER_INITIAL_COUNT, count)?;
    }
    // SAFETY: as in `calibrate_and_tick`: the timer's handler is armed and
    // every other maskable source is masked.
    unsafe { cpu::enable_interrupts() };
    Ok(())
}
