//! The kernel's first look at an NVMe controller, apart from its mapping
//! and reads (`docs/kernel.md`, "Reaching a device"): which function it is
//! (the first the walk kept of class 01, subclass 08, interface 02), its
//! register block from its first address register once sized, the
//! registers read and in what order, and the line, the none line and each
//! error line; then the reset that takes it from the firmware (CC.EN
//! cleared, CSTS.RDY waited for against the reference clock, within
//! CAP.TO), bus mastering turned off after it whatever it gave (`take`),
//! and its line and error lines. `kernel/src/storage.rs` takes the steps; the `bismuth-nvme` library decodes every register and gives the
//! value CC is written with. CC is the only register written: no enable, no
//! queues, no command.
//!
//! This file has no hardware code, so `xtask` also compiles it on the
//! development machine (with `#[path]`) and runs the tests at the bottom.

// `xtask` tests the decisions; some items only the kernel uses.
#![cfg_attr(test, allow(dead_code))]

use bismuth_nvme::{Capabilities, Configuration, ControllerStatus, Version, register};
use bismuth_pci::Bar;
use bismuth_timers::{Rate, Rounding};

use crate::acpi::Line;
use crate::found::{self, ConfigError, Found, Kept, Mastering, SizedBar};
use crate::pci::{self, Location};
use crate::space::DeviceError;
use crate::timing::{self, Counter, Tally, TimerError};

/// Mass storage (01), non-volatile memory (08), NVM Express (02): the class
/// code an NVMe controller has (PCI Local Bus Specification 3.0, appendix
/// D, "Class Codes", for 01; subclass 08 and interface 02 from the PCI
/// Code and ID Assignment Specification, written from memory).
pub const CLASS: (u8, u8, u8) = (0x01, 0x08, 0x02);
/// The largest register block mapped: 2 MiB. The registers take 4 KiB and
/// the doorbells follow (NVM Express 1.4, "Register Definition"): with the
/// narrowest stride, the 65,536 queue pairs the specification allows take
/// 512 KiB more. A larger block is refused rather than mapped, since the
/// device area never gives addresses back.
pub const MAX_BLOCK: u64 = 2 << 20;

/// The first function the walk kept with an NVMe controller's class.
pub fn find<B>(kept: &Kept<B>) -> Option<Found> {
    kept.functions()
        .find(|f| (f.class.class, f.class.subclass, f.class.interface) == CLASS)
        .copied()
}

/// A way the step fails. Each is a line of its own; the kernel carries on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NvmeError {
    /// The function's bus is not among the mappings the walk kept.
    NoBus,
    /// Sizing the first address register failed.
    Sizing(ConfigError),
    /// The first address register is not implemented.
    Unimplemented,
    /// The first address register is an I/O one, not memory.
    NotMemory,
    /// The firmware left the first address register at address 0.
    NoAddress,
    /// The register block is larger than [`MAX_BLOCK`], this many bytes.
    TooLarge(u64),
    /// The block could not be mapped, or its pages are not as mapped.
    Map(DeviceError),
    /// The block's mapping took other table frames than planned.
    Frames { planned: u64, taken: u64 },
    /// Turning memory decoding on failed.
    Decoding(ConfigError),
    /// A controller register could not be read: the offsets are the
    /// kernel's own, so this is the kernel's fault.
    Read(DeviceError),
}

/// Where the register block is: from its first address register sized.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Block {
    pub base: u64,
    pub length: u64,
}

/// The register block `sized`, the first address register (NVM Express
/// 1.4, "PCI Header": MLBAR and MUBAR, the controller's registers), names:
/// refused if it is not implemented, is not memory, has no address or is
/// larger than [`MAX_BLOCK`].
pub fn block(sized: &SizedBar) -> Result<Block, NvmeError> {
    let length = sized.size.ok_or(NvmeError::Unimplemented)?;
    let Bar::Memory { base, .. } = sized.bar else {
        return Err(NvmeError::NotMemory);
    };
    if base == 0 {
        return Err(NvmeError::NoAddress);
    }
    if length > MAX_BLOCK {
        return Err(NvmeError::TooLarge(length));
    }
    Ok(Block { base, length })
}

/// The controller's registers, a 32-bit register at a time.
pub trait Controller {
    /// The register `offset` bytes into the block.
    fn read(&mut self, offset: u64) -> Result<u32, DeviceError>;
    /// Writes `value` to the register `offset` bytes into the block. Only
    /// [`reset`] writes, and only CC.
    fn write(&mut self, offset: u64, value: u32) -> Result<(), DeviceError>;
}

/// The registers read, as read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Values {
    pub capabilities: u64,
    pub version: u32,
    pub configuration: u32,
    pub status: u32,
}

/// Reads CAP, VS, CC and CSTS (NVM Express 1.4, "Register Definition"), in
/// that order, CAP as two 32-bit reads, low half first. Reading them
/// changes nothing on the controller; nothing is written.
pub fn read_registers(controller: &mut impl Controller) -> Result<Values, DeviceError> {
    let cap = register::CAP as u64;
    let low = controller.read(cap)?;
    let high = controller.read(cap + 4)?;
    Ok(Values {
        capabilities: u64::from(high) << 32 | u64::from(low),
        version: controller.read(register::VS as u64)?,
        configuration: controller.read(register::CC as u64)?,
        status: controller.read(register::CSTS as u64)?,
    })
}

/// What the step reached.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reached {
    pub at: Location,
    /// The first address register, as the firmware left it.
    pub bar: Bar,
    pub size: u64,
    pub values: Values,
    /// The table frames the mapping took, and the frames in use after.
    pub frames: u64,
    pub in_use: u64,
}

/// `BISMUTH KERNEL NVME <ssss:bb:dd.f> bar0=<kind>:<address>
/// size=<bytes> version=<major.minor.tertiary> entries=<n>
/// contiguous=<0|1> stride=<bytes> timeout=<ms>ms pages=<bytes>-<bytes>
/// enabled=<0|1> ready=<0|1> fatal=<0|1> frames=<n> in-use=<n>`: where the
/// controller is, its first address register as the firmware left it and
/// the bytes it decodes, then as the library reads them: the version; from
/// CAP the most entries an I/O queue may have (MQES, zero-based, plus one),
/// whether queues must be contiguous (CQR), the doorbell stride (4 <<
/// DSTRD bytes), the time to wait for ready (TO, in 500 ms) and the
/// smallest and largest memory page (MPSMIN, MPSMAX); from CC whether it is
/// enabled (or, for a value the library does not decode, ` cc=<value>` in
/// its place); from CSTS whether it is ready and whether it has had a fatal
/// error; then the table frames the mapping took and the frames in use
/// after it. Where the block is mapped is not on the line: it follows from
/// the device area, and the line must hold its widest figures in
/// [`Line::CAPACITY`].
pub fn line(reached: &Reached) -> Line {
    let values = &reached.values;
    let cap = Capabilities::read(values.capabilities);
    let version = Version::read(values.version);
    let status = ControllerStatus::read(values.status);
    let mut line = Line::new("BISMUTH KERNEL NVME ");
    pci::push_location(&mut line, reached.at).push(" bar0=");
    pci::push_bar(&mut line, reached.bar);
    line.push(" size=")
        .push_hex(reached.size)
        .push(" version=")
        .push_decimal(version.major.into())
        .push(".")
        .push_decimal(version.minor.into())
        .push(".")
        .push_decimal(version.tertiary.into())
        .push(" entries=")
        .push_decimal(u64::from(cap.max_entries) + 1)
        .push(" contiguous=")
        .push_decimal(cap.contiguous_required.into())
        .push(" stride=")
        .push_decimal(4 << cap.doorbell_stride)
        .push(" timeout=")
        .push_decimal(u64::from(cap.timeout) * 500)
        .push("ms pages=")
        .push_decimal(1 << cap.min_page_shift)
        .push("-")
        .push_decimal(1 << cap.max_page_shift);
    match Configuration::decode(values.configuration) {
        Some(configuration) => line
            .push(" enabled=")
            .push_decimal(configuration.enable.into()),
        None => line.push(" cc=").push_hex(values.configuration.into()),
    };
    line.push(" ready=")
        .push_decimal(status.ready.into())
        .push(" fatal=")
        .push_decimal(status.fatal.into())
        .push(" frames=")
        .push_decimal(reached.frames)
        .push(" in-use=")
        .push_decimal(reached.in_use);
    line
}

/// The line when the walk kept no NVMe controller.
pub const NONE: &str =
    "BISMUTH KERNEL NVME none: no function of class 01 08 02 among those the PCI walk kept";

/// `BISMUTH KERNEL NVME ERROR: <ssss:bb:dd.f> ` and what went wrong.
pub fn error_line(at: Location, error: &NvmeError) -> Line {
    let mut line = Line::new("BISMUTH KERNEL NVME ERROR: ");
    pci::push_location(&mut line, at).push(" ");
    match *error {
        NvmeError::NoBus => {
            line.push("its bus is not among the mappings the PCI walk kept");
        }
        NvmeError::Sizing(error) => {
            line.push("sizing its first address register: ");
            found::push_reason(&mut line, &error);
        }
        NvmeError::Unimplemented => {
            line.push("its first address register is not implemented");
        }
        NvmeError::NotMemory => {
            line.push("its first address register is not memory");
        }
        NvmeError::NoAddress => {
            line.push("its first address register has no address");
        }
        NvmeError::TooLarge(bytes) => {
            line.push("its register block is larger than 2 MiB: ")
                .push_hex(bytes);
        }
        NvmeError::Map(error) => {
            line.push("its register block may not be mapped: ");
            pci::push_device(&mut line, error);
        }
        NvmeError::Frames { planned, taken } => {
            line.push("its register block took ")
                .push_decimal(taken)
                .push(" table frames, not the ")
                .push_decimal(planned)
                .push(" planned");
        }
        NvmeError::Decoding(error) => {
            line.push("turning memory decoding on: ");
            found::push_reason(&mut line, &error);
        }
        NvmeError::Read(error) => {
            line.push("its registers may not be read: ");
            pci::push_device(&mut line, error);
        }
    }
    line
}

/// The reference clock a wait is timed against: the one the timer was
/// calibrated with (`controllers::Timekeeper` in the kernel).
pub trait Clock {
    /// Its rate.
    fn rate(&self) -> Rate;
    /// How its counter moves.
    fn counter(&self) -> Counter;
    /// Its counter as it reads now.
    fn read(&self) -> u64;
    /// Between two turns of a wait.
    fn pause(&self);
}

/// CAP.TO's unit, 500 ms (NVM Express 1.4, 3.1.1, CAP, "Timeout (TO)").
const TIMEOUT_UNIT_MS: u64 = 500;

/// A reset done: CC and CSTS as found, whether CC was written, CC as read
/// back (after the write, or as found), CSTS as the wait last read it, and
/// how long the wait for ready to clear took, from its first reading of
/// the clock (just after CC is read back, or with no write just after CSTS
/// is first read) to the turn whose read saw it, rounded up to whole
/// microseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reset {
    pub was_cc: u32,
    pub was_csts: u32,
    pub wrote: bool,
    pub cc: u32,
    pub csts: u32,
    pub waited_us: u64,
}

/// A way the reset fails. Each is a line of its own; the kernel carries on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResetError {
    /// A register read was refused: the offsets are the kernel's own, so
    /// this is the kernel's fault.
    Read(DeviceError),
    /// The write of CC was refused, so nothing was written: the offset is
    /// the kernel's own, so this is the kernel's fault.
    Write(DeviceError),
    /// The reference clock failed during a wait. `wrote`: CC had been
    /// written, so the controller is being reset with the outcome unseen.
    Clock { error: TimerError, wrote: bool },
    /// Enabled but not ready, and not ready within CAP.TO, `limit_ms`:
    /// CC was not written, since clearing EN while RDY is 0 has undefined
    /// results. `csts` as last read.
    NeverReady { csts: u32, limit_ms: u64 },
    /// CC read `read`, still enabled, after `wrote` was written.
    NotTaken { wrote: u32, read: u32 },
    /// Still ready `limit_ms`, CAP.TO, into the wait: after CC was written
    /// (`wrote`), or, with EN found 0 and nothing written, in a reset
    /// found under way. `csts` as last read.
    StillReady {
        csts: u32,
        limit_ms: u64,
        wrote: bool,
    },
    /// Ready cleared, but CSTS as the wait last read it, `csts`, has fatal
    /// status (CFS) set: after CC was written (`wrote`), or, with EN found
    /// 0 and nothing written, in a controller found disabled or at the end
    /// of a reset found under way. `found` is CSTS as first read, which
    /// says which, and whether fatal status was set already.
    Fatal { csts: u32, found: u32, wrote: bool },
}

impl From<DeviceError> for ResetError {
    fn from(error: DeviceError) -> ResetError {
        ResetError::Read(error)
    }
}

/// Resets the controller, whose CAP reads `capabilities`, and waits for it
/// to be disabled, timed by `clock` (NVM Express 1.4, 3.1.5, CC, "Enable
/// (EN)"; 3.1.6, CSTS, "Ready (RDY)"; 7.3.2, "Controller Level Reset"). CC
/// and CSTS are read first. A controller with EN 1 and RDY 0 is still
/// being enabled, and clearing EN then has undefined results, so it is
/// waited for to be ready first. One with EN 1 is then reset: CC written
/// once, as [`Configuration::disabling`] gives (EN and SHN cleared, every
/// other bit as read), and read back, EN 0. One with EN 0 is not written:
/// it is disabled, or with RDY 1 a reset begun before is still under way.
/// Either way CSTS is then read until RDY is 0. Each wait is bounded by
/// CAP.TO (the worst case for RDY to change either way), timed by the
/// clock, and is a counted loop besides (`timing::wait`); it reads CSTS at
/// least once, even when CAP.TO is 0. Fatal status (CFS) does not end a
/// wait, since a reset is what clears it (10.5, "Controller Fatal Status
/// Condition"), but still set once RDY is 0 it is an error. Only CC is
/// written; AQA, ASQ and ACQ, which a Controller Reset leaves as they are,
/// are not touched.
pub fn reset(
    controller: &mut impl Controller,
    capabilities: u64,
    clock: &impl Clock,
) -> Result<Reset, ResetError> {
    let limit_ms = u64::from(Capabilities::read(capabilities).timeout) * TIMEOUT_UNIT_MS;
    let cc = controller.read(register::CC as u64)?;
    let csts = controller.read(register::CSTS as u64)?;
    let enabled = Configuration::enabled(cc);
    if enabled && !ControllerStatus::read(csts).ready {
        let (seen, last) = wait_for(controller, clock, limit_ms, true, false)?;
        if seen.is_none() {
            return Err(ResetError::NeverReady {
                csts: last,
                limit_ms,
            });
        }
    }
    let mut now = cc;
    if enabled {
        let value = Configuration::disabling(cc);
        controller
            .write(register::CC as u64, value)
            .map_err(ResetError::Write)?;
        now = controller.read(register::CC as u64)?;
        if Configuration::enabled(now) {
            return Err(ResetError::NotTaken {
                wrote: value,
                read: now,
            });
        }
    }
    let (seen, last) = wait_for(controller, clock, limit_ms, false, enabled)?;
    let Some(ticks) = seen else {
        return Err(ResetError::StillReady {
            csts: last,
            limit_ms,
            wrote: enabled,
        });
    };
    if ControllerStatus::read(last).fatal {
        return Err(ResetError::Fatal {
            csts: last,
            found: csts,
            wrote: enabled,
        });
    }
    let waited_us = clock
        .rate()
        .to_nanoseconds(ticks, Rounding::Up)
        .map_or(u64::MAX, |ns| ns.div_ceil(1000));
    Ok(Reset {
        was_cc: cc,
        was_csts: csts,
        wrote: enabled,
        cc: now,
        csts: last,
        waited_us,
    })
}

/// Reads CSTS, timed by `clock`, until RDY reads `ready` or `limit_ms`
/// have gone by: the clock's ticks when it did (`None` if it did not), and
/// CSTS as last read. `wrote`, whether CC has been written, goes into a
/// clock error.
fn wait_for(
    controller: &mut impl Controller,
    clock: &impl Clock,
    limit_ms: u64,
    ready: bool,
    wrote: bool,
) -> Result<(Option<u64>, u32), ResetError> {
    let ns = limit_ms.saturating_mul(1_000_000);
    let limit = clock.rate().to_ticks(ns, Rounding::Up).unwrap_or(u64::MAX);
    let mut tally = Tally::new(clock.counter(), clock.read());
    let mut last = 0;
    let (ticks, seen) = timing::wait(
        &mut tally,
        limit,
        timing::turn_limit(ns),
        || clock.read(),
        || match controller.read(register::CSTS as u64) {
            Ok(csts) => {
                last = csts;
                (ControllerStatus::read(csts).ready == ready).then_some(Ok(()))
            }
            Err(error) => Some(Err(error)),
        },
        || clock.pause(),
    )
    .map_err(|error| ResetError::Clock { error, wrote })?;
    match seen {
        Some(Ok(())) => Ok((Some(ticks), last)),
        Some(Err(error)) => Err(error.into()),
        None => Ok((None, last)),
    }
}

/// What taking the controller from the firmware came to: the reset, and
/// bus mastering turned off after it, whatever the reset gave.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Taken {
    pub at: Location,
    pub reset: Result<Reset, ResetError>,
    pub master: Result<Mastering, ConfigError>,
}

/// Takes the controller `reached` describes from the firmware: resets it
/// through `controller` ([`reset`]), with the timeout of the CAP it read
/// from the controller, timed by `clock`; then, whatever the reset gave,
/// turns its bus mastering off through `config`
/// (`found::stop_bus_mastering`), so that a controller that did not reset
/// can still reach no memory. In that order: the reset is not met by a
/// controller whose outstanding work can no longer reach memory. Every
/// access of the reset comes before the first of the configuration
/// space's.
pub fn take(
    controller: &mut impl Controller,
    config: &mut impl found::Config,
    reached: &Reached,
    clock: &impl Clock,
) -> Taken {
    let reset = reset(controller, reached.values.capabilities, clock);
    let master = found::stop_bus_mastering(config);
    Taken {
        at: reached.at,
        reset,
        master,
    }
}

/// `BISMUTH KERNEL NVME RESET <ssss:bb:dd.f> was-enabled=<0|1>
/// was-ready=<0|1> wrote=<0|1> enabled=<0|1> ready=<0|1> fatal=<0|1>
/// waited=<n>us was-master=<0|1> master=0 command=<value>` when both
/// steps succeeded: CC.EN and CSTS.RDY as found, whether CC was written,
/// CC.EN as read back and CSTS.RDY and CSTS.CFS as the wait last read
/// them, the wait's time, bus mastering as found and as left, and the
/// command register as read back. Otherwise `BISMUTH KERNEL NVME RESET
/// ERROR: <ssss:bb:dd.f> `, what came of the reset (`disabled in <n>us`, or
/// what went wrong), `; ` and what came of bus mastering.
pub fn reset_line(taken: &Taken) -> Line {
    if let (Ok(reset), Ok(master)) = (taken.reset, taken.master) {
        let was = ControllerStatus::read(reset.was_csts);
        let now = ControllerStatus::read(reset.csts);
        let mut line = Line::new("BISMUTH KERNEL NVME RESET ");
        pci::push_location(&mut line, taken.at)
            .push(" was-enabled=")
            .push_decimal(Configuration::enabled(reset.was_cc).into())
            .push(" was-ready=")
            .push_decimal(was.ready.into())
            .push(" wrote=")
            .push_decimal(reset.wrote.into())
            .push(" enabled=")
            .push_decimal(Configuration::enabled(reset.cc).into())
            .push(" ready=")
            .push_decimal(now.ready.into())
            .push(" fatal=")
            .push_decimal(now.fatal.into())
            .push(" waited=")
            .push_decimal(reset.waited_us)
            .push("us was-master=")
            .push_decimal(master.was_on.into())
            .push(" master=0 command=")
            .push_hex(master.command.into());
        return line;
    }
    let mut line = Line::new("BISMUTH KERNEL NVME RESET ERROR: ");
    pci::push_location(&mut line, taken.at).push(" ");
    match taken.reset {
        // The kernel's own reset; one found under way; or none needed.
        Ok(reset) if reset.wrote => {
            line.push("disabled in ")
                .push_decimal(reset.waited_us)
                .push("us");
        }
        Ok(reset) if ControllerStatus::read(reset.was_csts).ready => {
            line.push("a reset found under way done in ")
                .push_decimal(reset.waited_us)
                .push("us");
        }
        Ok(_) => {
            line.push("found disabled");
        }
        Err(error) => push_reset_reason(&mut line, error),
    }
    line.push("; ");
    match taken.master {
        Ok(master) => {
            line.push(if master.was_on {
                "bus mastering turned off: command="
            } else {
                "bus mastering was off: command="
            })
            .push_hex(master.command.into());
        }
        Err(error) => {
            line.push("turning bus mastering off: ");
            found::push_reason(&mut line, &error);
        }
    }
    line
}

/// What went wrong with the reset, in words.
fn push_reset_reason(line: &mut Line, error: ResetError) {
    match error {
        ResetError::Read(error) => {
            line.push("a register may not be read: ");
            pci::push_device(line, error);
        }
        ResetError::Write(error) => {
            line.push("CC may not be written: ");
            match error {
                // The device area's words say "read" for either.
                DeviceError::Register(offset) => {
                    line.push("the register may not be written at ")
                        .push_hex(offset);
                }
                error => pci::push_device(line, error),
            }
        }
        ResetError::Clock { error, wrote } => {
            // Written, the controller is being reset with the outcome
            // unseen. The line's widest, with the widest of the clock's
            // words a wait gives, leaves no room to say more.
            line.push(if wrote {
                "CC written; the clock failed: "
            } else {
                "the clock failed: "
            });
            timing::push_timer_reason(line, error);
        }
        ResetError::NeverReady { csts, limit_ms } => {
            line.push("enabled but not ready within ")
                .push_decimal(limit_ms)
                .push(" ms, so not reset: csts=")
                .push_hex(csts.into());
        }
        ResetError::NotTaken { wrote, read } => {
            line.push("CC reads ")
                .push_hex(read.into())
                .push(" after ")
                .push_hex(wrote.into())
                .push(" was written: the reset did not take");
        }
        ResetError::StillReady {
            csts,
            limit_ms,
            wrote: true,
        } => {
            line.push("still ready ")
                .push_decimal(limit_ms)
                .push(" ms after CC was written: csts=")
                .push_hex(csts.into());
        }
        ResetError::StillReady {
            csts,
            limit_ms,
            wrote: false,
        } => {
            line.push("a reset found under way not done within ")
                .push_decimal(limit_ms)
                .push(" ms, CC not written: csts=")
                .push_hex(csts.into());
        }
        ResetError::Fatal { csts, found, wrote } => {
            let found = ControllerStatus::read(found);
            line.push(match (wrote, found.ready, found.fatal) {
                (true, _, true) => "fatal status still set after CC was written: csts=",
                (true, _, false) => "fatal status set after CC was written: csts=",
                (false, true, _) => {
                    "a reset found under way ended with fatal status set, CC not written: csts="
                }
                (false, false, true) => {
                    "found disabled with fatal status set, CC not written: csts="
                }
                (false, false, false) => {
                    "found disabled, then fatal status set, CC not written: csts="
                }
            })
            .push_hex(csts.into());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bismuth_pci::{Class, Width};

    const AT: Location = Location {
        segment: 0,
        bus: 0,
        device: 5,
        function: 0,
    };

    /// QEMU's controller's registers, as `nvme/tests/data/qemu-registers.md`
    /// says they were captured.
    struct Capture {
        bytes: &'static [u8],
        reads: Vec<u64>,
    }

    impl Controller for Capture {
        fn read(&mut self, offset: u64) -> Result<u32, DeviceError> {
            self.reads.push(offset);
            let at = offset as usize;
            let word = self
                .bytes
                .get(at..at + 4)
                .ok_or(DeviceError::Register(offset))?;
            Ok(u32::from_le_bytes(word.try_into().unwrap()))
        }

        fn write(&mut self, offset: u64, _: u32) -> Result<(), DeviceError> {
            panic!("the registers were written at {offset:#x}")
        }
    }

    fn qemu() -> Capture {
        Capture {
            bytes: include_bytes!("../../nvme/tests/data/qemu-registers.bin"),
            reads: Vec::new(),
        }
    }

    const QEMU_BAR: Bar = Bar::Memory {
        base: 0xC0_0000_0000,
        width: Width::Bits64,
        prefetchable: false,
    };

    #[test]
    fn qemus_controller_gives_its_line() {
        let mut capture = qemu();
        let values = read_registers(&mut capture).expect("read");
        assert_eq!(capture.reads, [0x00, 0x04, 0x08, 0x14, 0x1C]);
        // As the capture's description gives them.
        assert_eq!(
            values,
            Values {
                capabilities: 0x0040_0820_0F01_07FF,
                version: 0x0001_0400,
                configuration: 0x0046_0001,
                status: 0x0000_0001,
            }
        );
        let reached = Reached {
            at: AT,
            bar: QEMU_BAR,
            size: 0x4000,
            values,
            frames: 0,
            in_use: 9,
        };
        assert_eq!(
            line(&reached).as_str(),
            "BISMUTH KERNEL NVME 0000:00:05.0 bar0=m64:0xc000000000 size=0x4000 version=1.4.0 \
             entries=2048 contiguous=1 stride=4 timeout=7500ms pages=4096-65536 enabled=1 \
             ready=1 fatal=0 frames=0 in-use=9"
        );
        // After a reset, disabled and not ready; a value of CC the library
        // does not decode is given as read; another stride, a fatal error.
        let reached = Reached {
            values: Values {
                capabilities: 0x0000_0002_0000_0001,
                version: 0x0002_0001,
                configuration: 0x0000_0000,
                status: 0x0000_0002,
            },
            bar: Bar::Memory {
                base: 0xFEB0_0000,
                width: Width::Bits32,
                prefetchable: true,
            },
            ..reached
        };
        assert_eq!(
            line(&reached).as_str(),
            "BISMUTH KERNEL NVME 0000:00:05.0 bar0=m32p:0xfeb00000 size=0x4000 version=2.0.1 \
             entries=2 contiguous=0 stride=16 timeout=0ms pages=4096-4096 enabled=0 ready=0 \
             fatal=1 frames=0 in-use=9"
        );
        let undecoded = Reached {
            values: Values {
                configuration: 0x0000_0021,
                ..reached.values
            },
            ..reached
        };
        assert!(line(&undecoded).as_str().contains("-4096 cc=0x21 ready=0 "));
        // The longest line, every field at its widest (a block no larger
        // than [`MAX_BLOCK`], which takes at most 3 table frames, and 2^32
        // frames in use, 16 TiB), fits the line type.
        let widest = Reached {
            at: Location {
                segment: 0xFFFF,
                bus: 0xFF,
                device: 0x1F,
                function: 7,
            },
            bar: Bar::Memory {
                base: !0xF,
                width: Width::Reserved(3),
                prefetchable: true,
            },
            size: MAX_BLOCK,
            values: Values {
                capabilities: u64::MAX,
                version: u32::MAX,
                configuration: u32::MAX,
                status: u32::MAX,
            },
            frames: 3,
            in_use: u64::from(u32::MAX),
        };
        let text = line(&widest);
        assert!(text.as_str().ends_with(" frames=3 in-use=4294967295"));
        assert!(text.as_str().contains(" cc=0xffffffff "));
        assert!(
            text.as_str().len() < Line::CAPACITY,
            "{}",
            text.as_str().len()
        );
    }

    #[test]
    fn a_register_the_block_does_not_hold_is_an_error() {
        let mut short = Capture {
            bytes: &[0; 0x14],
            reads: Vec::new(),
        };
        assert_eq!(read_registers(&mut short), Err(DeviceError::Register(0x14)));
    }

    fn found(class: u32) -> crate::pci::Function {
        let mut bytes = [0u8; 64];
        bytes[0..2].copy_from_slice(&0x1B36u16.to_le_bytes());
        bytes[9..12].copy_from_slice(&class.to_le_bytes()[..3]);
        crate::pci::Function { at: AT, bytes }
    }

    #[test]
    fn the_first_function_of_the_class_is_the_controller() {
        let mut kept: Kept<()> = Kept::new();
        assert_eq!(find(&kept), None);
        // Other mass storage: SATA (01 06 01), NVMe's subclass with another
        // interface (01 08 01), another class with interface 02.
        for class in [0x01_06_01, 0x01_08_01, 0x02_08_02, 0x0C_03_30] {
            kept.functions.add(&found(class));
        }
        assert_eq!(find(&kept), None);
        let mut first = found(0x01_08_02);
        first.at.device = 7;
        kept.functions.add(&first);
        let mut second = found(0x01_08_02);
        second.at.device = 9;
        kept.functions.add(&second);
        let controller = find(&kept).expect("one");
        assert_eq!(controller.at.device, 7);
        assert_eq!(
            controller.class,
            Class {
                class: 1,
                subclass: 8,
                interface: 2
            }
        );
    }

    fn sized(bar: Bar, size: Option<u64>) -> SizedBar {
        SizedBar {
            slot: 0,
            bar,
            size,
            command: 0x0006,
        }
    }

    #[test]
    fn the_block_comes_from_the_first_address_register() {
        assert_eq!(
            block(&sized(QEMU_BAR, Some(0x4000))),
            Ok(Block {
                base: 0xC0_0000_0000,
                length: 0x4000
            })
        );
        // 2 MiB is the most; sizes are powers of two, so 4 MiB the least
        // refused.
        assert_eq!(
            block(&sized(QEMU_BAR, Some(0x20_0000))),
            Ok(Block {
                base: 0xC0_0000_0000,
                length: 0x20_0000
            })
        );
        assert_eq!(
            block(&sized(QEMU_BAR, Some(0x40_0000))),
            Err(NvmeError::TooLarge(0x40_0000))
        );
        assert_eq!(block(&sized(QEMU_BAR, None)), Err(NvmeError::Unimplemented));
        assert_eq!(
            block(&sized(Bar::Io { base: 0x6000 }, Some(32))),
            Err(NvmeError::NotMemory)
        );
        let unplaced = Bar::Memory {
            base: 0,
            width: Width::Bits64,
            prefetchable: false,
        };
        assert_eq!(
            block(&sized(unplaced, Some(0x4000))),
            Err(NvmeError::NoAddress)
        );
    }

    #[test]
    fn the_none_line_and_each_error_line() {
        assert_eq!(
            NONE,
            "BISMUTH KERNEL NVME none: no function of class 01 08 02 among those the PCI walk kept"
        );
        let start = "BISMUTH KERNEL NVME ERROR: 0000:00:05.0 ";
        for (error, text) in [
            (
                NvmeError::NoBus,
                "its bus is not among the mappings the PCI walk kept",
            ),
            (
                NvmeError::Sizing(ConfigError::NotRestored {
                    offset: 0x10,
                    wrote: 4,
                    read: 0xFFFF_C004,
                }),
                "sizing its first address register: the register at 0x10 reads 0xffffc004 \
                 after 0x4 was written back",
            ),
            (
                NvmeError::Unimplemented,
                "its first address register is not implemented",
            ),
            (
                NvmeError::NotMemory,
                "its first address register is not memory",
            ),
            (
                NvmeError::NoAddress,
                "its first address register has no address",
            ),
            (
                NvmeError::TooLarge(0x40_0000),
                "its register block is larger than 2 MiB: 0x400000",
            ),
            (
                NvmeError::Map(DeviceError::NoFrame),
                "its register block may not be mapped: no free frame for a table",
            ),
            (
                NvmeError::Map(DeviceError::InMap(0xC000_0000)),
                "its register block may not be mapped: the range shares a 2 MiB block the \
                 map maps at 0xc0000000",
            ),
            // The record's refusals: a block over a device mapped before,
            // such as a bus the walk mapped, and the records full.
            (
                NvmeError::Map(DeviceError::Mapped(0xE000_0000)),
                "its register block may not be mapped: the range overlaps a device mapped \
                 before at 0xe0000000",
            ),
            (
                NvmeError::Map(DeviceError::RecordFull(32)),
                "its register block may not be mapped: the record of device mappings is \
                 full, ranges: 32",
            ),
            (
                NvmeError::Map(DeviceError::TablesFull(16)),
                "its register block may not be mapped: the record of the kernel's table \
                 frames is full, runs: 16",
            ),
            (
                NvmeError::Frames {
                    planned: 0,
                    taken: 1,
                },
                "its register block took 1 table frames, not the 0 planned",
            ),
            (
                NvmeError::Decoding(ConfigError::DecodingOff(0x4)),
                "turning memory decoding on: memory decoding did not turn on: the command \
                 register reads 0x4",
            ),
            (
                NvmeError::Read(DeviceError::Register(0x1C)),
                "its registers may not be read: the register may not be read at 0x1c",
            ),
        ] {
            assert_eq!(error_line(AT, &error).as_str(), format!("{start}{text}"));
        }
    }

    /// QEMU's CAP: TO 0Fh, 7.5 s.
    const QEMU_CAP: u64 = 0x0040_0820_0F01_07FF;
    /// QEMU's CC as the firmware leaves it, and as the reset write gives it.
    const ENABLED: u32 = 0x0046_0001;
    const DISABLED: u32 = 0x0046_0000;

    /// A controller's CAP, VS, CC and CSTS: each read of CSTS takes the next
    /// value of `script` once there is one, else gives `csts` again; a
    /// write of CC is taken only with `takes`. Every access is recorded.
    struct Resetting {
        cap: u64,
        cc: u32,
        csts: u32,
        script: std::collections::VecDeque<u32>,
        /// The script starts only once CC has been written.
        after_write: bool,
        takes: bool,
        /// How a write is refused, if it is.
        refuse_write: Option<DeviceError>,
        /// A register whose reads are refused.
        refuse_read: Option<u64>,
        log: Vec<(char, u64, u32)>,
    }

    fn resetting(cc: u32, csts: u32, script: &[u32]) -> Resetting {
        Resetting {
            cap: QEMU_CAP,
            cc,
            csts,
            script: script.iter().copied().collect(),
            after_write: true,
            takes: true,
            refuse_write: None,
            refuse_read: None,
            log: Vec::new(),
        }
    }

    impl Resetting {
        fn writes(&self) -> Vec<(u64, u32)> {
            self.log
                .iter()
                .filter(|(kind, _, _)| *kind == 'w')
                .map(|&(_, at, value)| (at, value))
                .collect()
        }

        fn status_reads(&self) -> usize {
            self.log
                .iter()
                .filter(|&&(kind, at, _)| kind == 'r' && at == 0x1C)
                .count()
        }
    }

    impl Controller for Resetting {
        fn read(&mut self, offset: u64) -> Result<u32, DeviceError> {
            if self.refuse_read == Some(offset) {
                return Err(DeviceError::Register(offset));
            }
            let written = self.log.iter().any(|(kind, _, _)| *kind == 'w');
            let value = match offset {
                0x00 => self.cap as u32,
                0x04 => (self.cap >> 32) as u32,
                0x08 => 0x0001_0400,
                0x14 => self.cc,
                0x1C => {
                    if (written || !self.after_write)
                        && let Some(next) = self.script.pop_front()
                    {
                        self.csts = next;
                    }
                    self.csts
                }
                _ => return Err(DeviceError::Register(offset)),
            };
            self.log.push(('r', offset, value));
            Ok(value)
        }

        fn write(&mut self, offset: u64, value: u32) -> Result<(), DeviceError> {
            if let Some(error) = self.refuse_write {
                return Err(error);
            }
            assert_eq!(offset, 0x14, "only CC is written");
            self.log.push(('w', offset, value));
            if self.takes {
                self.cc = value;
            }
            Ok(())
        }
    }

    /// A 100 MHz clock, 64 bits up, that moves `step` ticks every read.
    struct Ticking {
        now: std::cell::Cell<u64>,
        step: u64,
        reads: std::cell::Cell<u64>,
    }

    fn ticking(step: u64) -> Ticking {
        Ticking {
            now: std::cell::Cell::new(1_000),
            step,
            reads: std::cell::Cell::new(0),
        }
    }

    impl Clock for Ticking {
        fn rate(&self) -> bismuth_timers::Rate {
            bismuth_timers::Rate::hz(100_000_000).unwrap()
        }

        fn counter(&self) -> crate::timing::Counter {
            crate::timing::Counter::Up64
        }

        fn read(&self) -> u64 {
            self.reads.set(self.reads.get() + 1);
            self.now.set(self.now.get() + self.step);
            self.now.get()
        }

        fn pause(&self) {}
    }

    #[test]
    fn a_controller_already_disabled_is_not_written() {
        let mut fake = resetting(DISABLED, 0, &[]);
        let clock = ticking(100);
        let reset = super::reset(&mut fake, QEMU_CAP, &clock).expect("reset");
        assert!(fake.writes().is_empty());
        assert_eq!(
            reset,
            Reset {
                was_cc: DISABLED,
                was_csts: 0,
                wrote: false,
                cc: DISABLED,
                csts: 0,
                // One turn: one read of the clock, 100 ticks of 10 ns.
                waited_us: 1,
            }
        );
        // A reset the firmware began and did not see through (EN 0, RDY
        // still 1) is waited for, not written again.
        let mut fake = resetting(DISABLED, 1, &[1, 1, 0]);
        fake.after_write = false;
        let reset = super::reset(&mut fake, QEMU_CAP, &clock).expect("reset");
        assert!(fake.writes().is_empty());
        assert_eq!((reset.wrote, reset.was_csts, reset.csts), (false, 1, 0));
    }

    #[test]
    fn the_reset_clears_enable_and_waits_for_ready_to_clear() {
        // At once: the first read of CSTS after the write.
        let mut fake = resetting(ENABLED, 1, &[0]);
        let clock = ticking(100);
        let reset = super::reset(&mut fake, QEMU_CAP, &clock).expect("reset");
        assert_eq!(fake.writes(), [(0x14, DISABLED)]);
        // CC and CSTS read, CC written and read back, CSTS read once.
        assert_eq!(
            fake.log,
            [
                ('r', 0x14, ENABLED),
                ('r', 0x1C, 1),
                ('w', 0x14, DISABLED),
                ('r', 0x14, DISABLED),
                ('r', 0x1C, 0),
            ]
        );
        assert_eq!(
            reset,
            Reset {
                was_cc: ENABLED,
                was_csts: 1,
                wrote: true,
                cc: DISABLED,
                csts: 0,
                waited_us: 1,
            }
        );
        // After several reads: 10 ms a read, ready clearing at the fourth.
        let mut fake = resetting(ENABLED, 1, &[1, 1, 1, 0]);
        let clock = ticking(1_000_000);
        let reset = super::reset(&mut fake, QEMU_CAP, &clock).expect("reset");
        assert_eq!(fake.status_reads(), 1 + 4);
        assert_eq!(reset.waited_us, 40_000);
        assert_eq!(reset.csts, 0);
        // A shutdown notification left in CC is not sent again.
        let mut fake = resetting(0x0046_4001, 1, &[0]);
        super::reset(&mut fake, QEMU_CAP, &ticking(1)).expect("reset");
        assert_eq!(fake.writes(), [(0x14, DISABLED)]);
    }

    #[test]
    fn a_controller_still_ready_past_its_timeout_is_an_error() {
        // 1 ms a read: 7,500 reads reach CAP.TO's 7.5 s.
        let mut fake = resetting(ENABLED, 1, &[]);
        let clock = ticking(100_000);
        assert_eq!(
            super::reset(&mut fake, QEMU_CAP, &clock),
            Err(ResetError::StillReady {
                csts: 1,
                limit_ms: 7_500,
                wrote: true
            })
        );
        assert_eq!(fake.writes(), [(0x14, DISABLED)]);
        // The wait ends at the timeout, not before and not long after.
        let polls = fake.status_reads() - 1;
        assert!((7_500..=7_501).contains(&polls), "{polls}");
        // To the tick: CAP.TO 1, 500 ms, is 50,000,000 ticks, read every
        // 50, so the wait reads CSTS exactly 1,000,000 times.
        let cap = QEMU_CAP & !(0xFF << 24) | 1 << 24;
        let mut fake = resetting(ENABLED, 1, &[]);
        assert_eq!(
            super::reset(&mut fake, cap, &ticking(50)),
            Err(ResetError::StillReady {
                csts: 1,
                limit_ms: 500,
                wrote: true
            })
        );
        assert_eq!(fake.status_reads() - 1, 1_000_000);
        // A timeout of 0: CSTS read once after the write.
        let cap = QEMU_CAP & !(0xFF << 24);
        let mut fake = resetting(ENABLED, 1, &[]);
        assert_eq!(
            super::reset(&mut fake, cap, &ticking(1)),
            Err(ResetError::StillReady {
                csts: 1,
                limit_ms: 0,
                wrote: true
            })
        );
        assert_eq!(fake.status_reads(), 2);
        // A clock that stops ends the wait too, with the clock's words.
        let mut fake = resetting(ENABLED, 1, &[]);
        assert_eq!(
            super::reset(&mut fake, QEMU_CAP, &ticking(0)),
            Err(ResetError::Clock {
                error: TimerError::StoppedWaiting(crate::timing::STALL_READS),
                wrote: true
            })
        );
        // A reset found under way (EN 0, RDY 1) that outlasts the timeout,
        // or whose wait the clock ends: nothing was written.
        let mut fake = resetting(DISABLED, 1, &[]);
        fake.after_write = false;
        assert_eq!(
            super::reset(&mut fake, QEMU_CAP, &ticking(100_000)),
            Err(ResetError::StillReady {
                csts: 1,
                limit_ms: 7_500,
                wrote: false
            })
        );
        let mut fake = resetting(DISABLED, 1, &[]);
        assert_eq!(
            super::reset(&mut fake, QEMU_CAP, &ticking(0)),
            Err(ResetError::Clock {
                error: TimerError::StoppedWaiting(crate::timing::STALL_READS),
                wrote: false
            })
        );
        // The clock failing in the wait for ready, before any write.
        let mut fake = resetting(ENABLED, 0, &[]);
        fake.after_write = false;
        assert_eq!(
            super::reset(&mut fake, QEMU_CAP, &ticking(0)),
            Err(ResetError::Clock {
                error: TimerError::StoppedWaiting(crate::timing::STALL_READS),
                wrote: false
            })
        );
        assert!(fake.writes().is_empty());
    }

    #[test]
    fn fatal_status_after_the_reset_is_an_error() {
        // Fatal status appears during the wait, and stays once ready
        // clears: not set as found.
        let mut fake = resetting(ENABLED, 1, &[1, 3, 2]);
        assert_eq!(
            super::reset(&mut fake, QEMU_CAP, &ticking(100)),
            Err(ResetError::Fatal {
                csts: 2,
                found: 1,
                wrote: true
            })
        );
        // Set as found, and still set once ready clears.
        let mut fake = resetting(ENABLED, 3, &[3, 2]);
        assert_eq!(
            super::reset(&mut fake, QEMU_CAP, &ticking(100)),
            Err(ResetError::Fatal {
                csts: 2,
                found: 3,
                wrote: true
            })
        );
        // A reset found under way (EN 0, RDY 1) that ends with fatal status
        // set: nothing written.
        let mut fake = Resetting {
            after_write: false,
            ..resetting(DISABLED, 1, &[1, 1, 2])
        };
        assert_eq!(
            super::reset(&mut fake, QEMU_CAP, &ticking(100)),
            Err(ResetError::Fatal {
                csts: 2,
                found: 1,
                wrote: false
            })
        );
        assert!(fake.writes().is_empty());
        // Fatal status the firmware left, which the reset clears (NVM
        // Express 1.4, 10.5: the host resets the controller): no error.
        let mut fake = resetting(ENABLED, 3, &[3, 0]);
        let reset = super::reset(&mut fake, QEMU_CAP, &ticking(100)).expect("reset");
        assert_eq!((reset.was_csts, reset.csts), (3, 0));
        // Fatal and still ready at the timeout: the timeout, with CSTS.
        let mut fake = resetting(ENABLED, 3, &[]);
        assert_eq!(
            super::reset(&mut fake, QEMU_CAP, &ticking(100_000)),
            Err(ResetError::StillReady {
                csts: 3,
                limit_ms: 7_500,
                wrote: true
            })
        );
        // Disabled by the firmware with fatal status set.
        let mut fake = resetting(DISABLED, 2, &[]);
        assert_eq!(
            super::reset(&mut fake, QEMU_CAP, &ticking(100)),
            Err(ResetError::Fatal {
                csts: 2,
                found: 2,
                wrote: false
            })
        );
        assert!(fake.writes().is_empty());
    }

    #[test]
    fn a_cc_that_does_not_take_the_write_is_an_error() {
        let mut fake = resetting(ENABLED, 1, &[0]);
        fake.takes = false;
        assert_eq!(
            super::reset(&mut fake, QEMU_CAP, &ticking(100)),
            Err(ResetError::NotTaken {
                wrote: DISABLED,
                read: ENABLED
            })
        );
        // No wait for a reset that did not start.
        assert_eq!(fake.status_reads(), 1);
        // A refused write is the kernel's own fault.
        let mut fake = resetting(ENABLED, 1, &[0]);
        fake.refuse_write = Some(DeviceError::Register(0x14));
        assert_eq!(
            super::reset(&mut fake, QEMU_CAP, &ticking(100)),
            Err(ResetError::Write(DeviceError::Register(0x14)))
        );
        // A refused read, before anything is written.
        let mut fake = resetting(ENABLED, 1, &[0]);
        fake.refuse_read = Some(0x1C);
        assert_eq!(
            super::reset(&mut fake, QEMU_CAP, &ticking(100)),
            Err(ResetError::Read(DeviceError::Register(0x1C)))
        );
        assert!(fake.writes().is_empty());
    }

    #[test]
    fn an_enabled_controller_not_yet_ready_is_reset_once_ready() {
        // Clearing EN while RDY is 0 has undefined results (NVM Express
        // 1.4, CC.EN), so ready is waited for first.
        let mut fake = resetting(ENABLED, 0, &[0, 0, 1, 0]);
        fake.after_write = false;
        let clock = ticking(100);
        let reset = super::reset(&mut fake, QEMU_CAP, &clock).expect("reset");
        assert_eq!(fake.writes(), [(0x14, DISABLED)]);
        let written = fake.log.iter().position(|(kind, _, _)| *kind == 'w');
        assert_eq!(written, Some(4), "written once ready read 1");
        assert_eq!((reset.was_csts, reset.csts, reset.wrote), (0, 0, true));
        // Never ready: not written at all.
        let mut fake = resetting(ENABLED, 0, &[]);
        fake.after_write = false;
        assert_eq!(
            super::reset(&mut fake, QEMU_CAP, &ticking(100_000)),
            Err(ResetError::NeverReady {
                csts: 0,
                limit_ms: 7_500
            })
        );
        assert!(fake.writes().is_empty());
    }

    #[test]
    fn the_reset_line_and_each_error_line() {
        let done = Reset {
            was_cc: ENABLED,
            was_csts: 1,
            wrote: true,
            cc: 0,
            csts: 0,
            waited_us: 12,
        };
        let off = Ok(Mastering {
            was_on: true,
            command: 0x0003,
        });
        let taken = Taken {
            at: AT,
            reset: Ok(done),
            master: off,
        };
        assert_eq!(
            reset_line(&taken).as_str(),
            "BISMUTH KERNEL NVME RESET 0000:00:05.0 was-enabled=1 was-ready=1 wrote=1 \
             enabled=0 ready=0 fatal=0 waited=12us was-master=1 master=0 command=0x3"
        );
        let start = "BISMUTH KERNEL NVME RESET ERROR: 0000:00:05.0 ";
        for (reset, master, text) in [
            (
                Ok(done),
                Err(ConfigError::StillMastering(0x7)),
                "disabled in 12us; turning bus mastering off: bus mastering did not turn off: \
                 the command register reads 0x7",
            ),
            (
                Err(ResetError::StillReady {
                    csts: 1,
                    limit_ms: 7_500,
                    wrote: true,
                }),
                off,
                "still ready 7500 ms after CC was written: csts=0x1; bus mastering turned off: \
                 command=0x3",
            ),
            (
                Err(ResetError::StillReady {
                    csts: 1,
                    limit_ms: 7_500,
                    wrote: false,
                }),
                off,
                "a reset found under way not done within 7500 ms, CC not written: csts=0x1; \
                 bus mastering turned off: command=0x3",
            ),
            (
                Err(ResetError::NeverReady {
                    csts: 0,
                    limit_ms: 7_500,
                }),
                Ok(Mastering {
                    was_on: false,
                    command: 0x0002,
                }),
                "enabled but not ready within 7500 ms, so not reset: csts=0x0; bus mastering \
                 was off: command=0x2",
            ),
            (
                Err(ResetError::Fatal {
                    csts: 2,
                    found: 3,
                    wrote: true,
                }),
                off,
                "fatal status still set after CC was written: csts=0x2; bus mastering turned \
                 off: command=0x3",
            ),
            (
                Err(ResetError::Fatal {
                    csts: 2,
                    found: 1,
                    wrote: true,
                }),
                off,
                "fatal status set after CC was written: csts=0x2; bus mastering turned off: \
                 command=0x3",
            ),
            (
                Err(ResetError::Fatal {
                    csts: 2,
                    found: 2,
                    wrote: false,
                }),
                off,
                "found disabled with fatal status set, CC not written: csts=0x2; bus mastering \
                 turned off: command=0x3",
            ),
            (
                Err(ResetError::Fatal {
                    csts: 2,
                    found: 0,
                    wrote: false,
                }),
                off,
                "found disabled, then fatal status set, CC not written: csts=0x2; bus mastering \
                 turned off: command=0x3",
            ),
            (
                Err(ResetError::Fatal {
                    csts: 2,
                    found: 1,
                    wrote: false,
                }),
                off,
                "a reset found under way ended with fatal status set, CC not written: csts=0x2; \
                 bus mastering turned off: command=0x3",
            ),
            (
                Err(ResetError::NotTaken {
                    wrote: DISABLED,
                    read: ENABLED,
                }),
                off,
                "CC reads 0x460001 after 0x460000 was written: the reset did not take; bus \
                 mastering turned off: command=0x3",
            ),
            (
                Err(ResetError::Read(DeviceError::Register(0x1C))),
                Err(ConfigError::Access(DeviceError::Register(0x4))),
                "a register may not be read: the register may not be read at 0x1c; \
                 turning bus mastering off: the register may not be read at 0x4",
            ),
            (
                Err(ResetError::Write(DeviceError::Register(0x14))),
                off,
                "CC may not be written: the register may not be written at 0x14; bus \
                 mastering turned off: command=0x3",
            ),
            (
                Err(ResetError::Write(DeviceError::Unaligned(0xC0_0000_0016))),
                off,
                "CC may not be written: the register is not 4-byte aligned at 0xc000000016; \
                 bus mastering turned off: command=0x3",
            ),
            (
                Err(ResetError::Clock {
                    error: TimerError::SpinLimit(7),
                    wrote: false,
                }),
                off,
                "the clock failed: a wait reached its bound of 7 turns; bus mastering turned \
                 off: command=0x3",
            ),
            (
                Err(ResetError::Clock {
                    error: TimerError::SpinLimit(7),
                    wrote: true,
                }),
                off,
                "CC written; the clock failed: a wait reached its bound of 7 turns; bus \
                 mastering turned off: command=0x3",
            ),
        ] {
            let taken = Taken {
                at: AT,
                reset,
                master,
            };
            assert_eq!(reset_line(&taken).as_str(), format!("{start}{text}"));
        }
        // The longest lines fit the line type.
        let widest = Location {
            segment: 0xFFFF,
            bus: 0xFF,
            device: 0x1F,
            function: 7,
        };
        for reset in [
            Ok(Reset {
                was_cc: u32::MAX,
                was_csts: u32::MAX,
                wrote: true,
                cc: u32::MAX,
                csts: u32::MAX,
                waited_us: u64::MAX,
            }),
            Err(ResetError::NeverReady {
                csts: u32::MAX,
                limit_ms: 127_500,
            }),
            Err(ResetError::NotTaken {
                wrote: u32::MAX,
                read: u32::MAX,
            }),
            Err(ResetError::StillReady {
                csts: u32::MAX,
                limit_ms: 127_500,
                wrote: true,
            }),
            Err(ResetError::StillReady {
                csts: u32::MAX,
                limit_ms: 127_500,
                wrote: false,
            }),
            // Each wording of fatal status: as found 3 (ready and fatal), 1,
            // 2 and 0.
            Err(ResetError::Fatal {
                csts: u32::MAX,
                found: 3,
                wrote: true,
            }),
            Err(ResetError::Fatal {
                csts: u32::MAX,
                found: 1,
                wrote: true,
            }),
            Err(ResetError::Fatal {
                csts: u32::MAX,
                found: 1,
                wrote: false,
            }),
            Err(ResetError::Fatal {
                csts: u32::MAX,
                found: 2,
                wrote: false,
            }),
            Err(ResetError::Fatal {
                csts: u32::MAX,
                found: 0,
                wrote: false,
            }),
            // A good reset with nothing written: one found under way, and
            // one found disabled.
            Ok(Reset {
                was_cc: 0,
                was_csts: 1,
                wrote: false,
                cc: 0,
                csts: 0,
                waited_us: u64::MAX,
            }),
            Ok(Reset {
                was_cc: 0,
                was_csts: 0,
                wrote: false,
                cc: 0,
                csts: 0,
                waited_us: u64::MAX,
            }),
            Err(ResetError::Read(DeviceError::Register(u64::MAX))),
            Err(ResetError::Write(DeviceError::Register(u64::MAX))),
            Err(ResetError::Write(DeviceError::Unaligned(u64::MAX))),
            Err(ResetError::Clock {
                error: TimerError::Backwards {
                    from: u64::MAX,
                    to: u64::MAX,
                },
                wrote: false,
            }),
            Err(ResetError::Clock {
                error: TimerError::Backwards {
                    from: u64::MAX,
                    to: u64::MAX,
                },
                wrote: true,
            }),
        ] {
            for master in [
                Ok(Mastering {
                    was_on: true,
                    command: u16::MAX,
                }),
                Err(ConfigError::StillMastering(u16::MAX)),
            ] {
                let taken = Taken {
                    at: widest,
                    reset,
                    master,
                };
                let text = reset_line(&taken);
                assert!(text.as_str().len() < Line::CAPACITY, "{}", text.as_str());
            }
        }
    }

    /// Every access to the controller (`'c'`) and to its function (`'f'`),
    /// in one order: which, read or write, the offset.
    type Order = std::cell::RefCell<Vec<(char, char, u64)>>;

    /// `inner`, each access of which also goes on `order` as `which`.
    struct Logged<'a, T> {
        inner: &'a mut T,
        which: char,
        order: &'a Order,
    }

    impl<T: Controller> Controller for Logged<'_, T> {
        fn read(&mut self, offset: u64) -> Result<u32, DeviceError> {
            self.order.borrow_mut().push((self.which, 'r', offset));
            self.inner.read(offset)
        }

        fn write(&mut self, offset: u64, value: u32) -> Result<(), DeviceError> {
            self.order.borrow_mut().push((self.which, 'w', offset));
            self.inner.write(offset, value)
        }
    }

    impl<T: found::Config> found::Config for Logged<'_, T> {
        fn read(&mut self, offset: u64) -> Result<u32, DeviceError> {
            self.order.borrow_mut().push((self.which, 'r', offset));
            self.inner.read(offset)
        }

        fn write(&mut self, offset: u64, value: u32) -> Result<(), DeviceError> {
            self.order.borrow_mut().push((self.which, 'w', offset));
            self.inner.write(offset, value)
        }
    }

    /// The controller's function: only its command register is used, the
    /// status half `0x0010`; a write is taken only with `takes`, and every
    /// one is recorded.
    struct Function {
        dword: u32,
        takes: bool,
        refuse_read: bool,
        writes: Vec<u32>,
    }

    fn function(command: u16) -> Function {
        Function {
            dword: 0x0010_0000 | u32::from(command),
            takes: true,
            refuse_read: false,
            writes: Vec::new(),
        }
    }

    impl found::Config for Function {
        fn read(&mut self, offset: u64) -> Result<u32, DeviceError> {
            assert_eq!(offset, 0x04, "only the command register is read");
            if self.refuse_read {
                return Err(DeviceError::Register(offset));
            }
            Ok(self.dword)
        }

        fn write(&mut self, offset: u64, value: u32) -> Result<(), DeviceError> {
            assert_eq!(offset, 0x04, "only the command register is written");
            self.writes.push(value);
            if self.takes {
                self.dword = self.dword & 0xFFFF_0000 | value & 0xFFFF;
            }
            Ok(())
        }
    }

    /// What was reached of `fake`, its registers read from it as the
    /// kernel reads them; the reads are then taken off its log.
    fn reached_from(fake: &mut Resetting) -> Reached {
        let values = read_registers(fake).expect("read");
        fake.log.clear();
        Reached {
            at: AT,
            bar: QEMU_BAR,
            size: 0x4000,
            values,
            frames: 0,
            in_use: 9,
        }
    }

    /// Takes `fake`, whose function is `function`, timed by `clock`; also
    /// gives the order of their accesses. `fake`'s registers are not read
    /// first, so that a script that starts before the write is kept whole:
    /// what was reached is made of its fields.
    fn take_logged(
        fake: &mut Resetting,
        function: &mut Function,
        clock: &Ticking,
    ) -> (Taken, Vec<(char, char, u64)>) {
        let reached = Reached {
            at: AT,
            bar: QEMU_BAR,
            size: 0x4000,
            values: Values {
                capabilities: fake.cap,
                version: 0x0001_0400,
                configuration: fake.cc,
                status: fake.csts,
            },
            frames: 0,
            in_use: 9,
        };
        let order = Order::default();
        let taken = take(
            &mut Logged {
                inner: fake,
                which: 'c',
                order: &order,
            },
            &mut Logged {
                inner: function,
                which: 'f',
                order: &order,
            },
            &reached,
            clock,
        );
        (taken, order.into_inner())
    }

    /// Whether every access to the function comes after every access to
    /// the controller, and there is one.
    fn function_last(order: &[(char, char, u64)]) -> bool {
        match order.iter().position(|access| access.0 == 'f') {
            Some(first) => order[first..].iter().all(|access| access.0 == 'f'),
            None => false,
        }
    }

    #[test]
    fn taking_resets_first_then_turns_bus_mastering_off() {
        let mut fake = resetting(ENABLED, 1, &[1, 1, 0]);
        let mut function = function(0x0007);
        let (taken, order) = take_logged(&mut fake, &mut function, &ticking(100));
        assert_eq!(
            order,
            [
                ('c', 'r', 0x14),
                ('c', 'r', 0x1C),
                ('c', 'w', 0x14),
                ('c', 'r', 0x14),
                ('c', 'r', 0x1C),
                ('c', 'r', 0x1C),
                ('c', 'r', 0x1C),
                ('f', 'r', 0x04),
                ('f', 'w', 0x04),
                ('f', 'r', 0x04),
            ]
        );
        // Bit 2 cleared, the others as read, the status half as zeros.
        assert_eq!(function.writes, [0x0000_0003]);
        assert_eq!(function.dword, 0x0010_0003);
        assert_eq!(
            taken.master,
            Ok(Mastering {
                was_on: true,
                command: 0x0003
            })
        );
        assert_eq!(
            reset_line(&taken).as_str(),
            "BISMUTH KERNEL NVME RESET 0000:00:05.0 was-enabled=1 was-ready=1 wrote=1 \
             enabled=0 ready=0 fatal=0 waited=3us was-master=1 master=0 command=0x3"
        );
    }

    #[test]
    fn bus_mastering_is_turned_off_whatever_the_reset_gave() {
        let stopped = TimerError::StoppedWaiting(crate::timing::STALL_READS);
        let never_ready = Resetting {
            after_write: false,
            ..resetting(ENABLED, 0, &[])
        };
        let found_under_way = Resetting {
            after_write: false,
            ..resetting(DISABLED, 1, &[])
        };
        for (mut fake, step, error, text) in [
            (
                Resetting {
                    refuse_read: Some(0x14),
                    ..resetting(ENABLED, 1, &[0])
                },
                100,
                ResetError::Read(DeviceError::Register(0x14)),
                "a register may not be read: the register may not be read at 0x14",
            ),
            (
                Resetting {
                    refuse_write: Some(DeviceError::Register(0x14)),
                    ..resetting(ENABLED, 1, &[0])
                },
                100,
                ResetError::Write(DeviceError::Register(0x14)),
                "CC may not be written: the register may not be written at 0x14",
            ),
            (
                Resetting {
                    refuse_write: Some(DeviceError::Unaligned(0xC0_0000_0016)),
                    ..resetting(ENABLED, 1, &[0])
                },
                100,
                ResetError::Write(DeviceError::Unaligned(0xC0_0000_0016)),
                "CC may not be written: the register is not 4-byte aligned at 0xc000000016",
            ),
            (
                resetting(ENABLED, 1, &[]),
                0,
                ResetError::Clock {
                    error: stopped,
                    wrote: true,
                },
                "CC written; the clock failed: the reference clock stopped: it read the same \
                 100000 times in a row",
            ),
            (
                resetting(DISABLED, 1, &[]),
                0,
                ResetError::Clock {
                    error: stopped,
                    wrote: false,
                },
                "the clock failed: the reference clock stopped: it read the same 100000 times \
                 in a row",
            ),
            (
                never_ready,
                100_000,
                ResetError::NeverReady {
                    csts: 0,
                    limit_ms: 7_500,
                },
                "enabled but not ready within 7500 ms, so not reset: csts=0x0",
            ),
            (
                Resetting {
                    takes: false,
                    ..resetting(ENABLED, 1, &[0])
                },
                100,
                ResetError::NotTaken {
                    wrote: DISABLED,
                    read: ENABLED,
                },
                "CC reads 0x460001 after 0x460000 was written: the reset did not take",
            ),
            (
                resetting(ENABLED, 1, &[]),
                100_000,
                ResetError::StillReady {
                    csts: 1,
                    limit_ms: 7_500,
                    wrote: true,
                },
                "still ready 7500 ms after CC was written: csts=0x1",
            ),
            (
                found_under_way,
                100_000,
                ResetError::StillReady {
                    csts: 1,
                    limit_ms: 7_500,
                    wrote: false,
                },
                "a reset found under way not done within 7500 ms, CC not written: csts=0x1",
            ),
            (
                resetting(ENABLED, 1, &[2]),
                100,
                ResetError::Fatal {
                    csts: 2,
                    found: 1,
                    wrote: true,
                },
                "fatal status set after CC was written: csts=0x2",
            ),
            (
                resetting(ENABLED, 3, &[2]),
                100,
                ResetError::Fatal {
                    csts: 2,
                    found: 3,
                    wrote: true,
                },
                "fatal status still set after CC was written: csts=0x2",
            ),
            (
                resetting(DISABLED, 2, &[]),
                100,
                ResetError::Fatal {
                    csts: 2,
                    found: 2,
                    wrote: false,
                },
                "found disabled with fatal status set, CC not written: csts=0x2",
            ),
            (
                Resetting {
                    after_write: false,
                    ..resetting(DISABLED, 0, &[0, 2])
                },
                100,
                ResetError::Fatal {
                    csts: 2,
                    found: 0,
                    wrote: false,
                },
                "found disabled, then fatal status set, CC not written: csts=0x2",
            ),
            (
                Resetting {
                    after_write: false,
                    ..resetting(DISABLED, 1, &[1, 2])
                },
                100,
                ResetError::Fatal {
                    csts: 2,
                    found: 1,
                    wrote: false,
                },
                "a reset found under way ended with fatal status set, CC not written: csts=0x2",
            ),
        ] {
            let mut function = function(0x0007);
            let (taken, order) = take_logged(&mut fake, &mut function, &ticking(step));
            assert_eq!(taken.reset, Err(error), "{text}");
            assert!(function_last(&order), "{text}: {order:?}");
            assert_eq!(function.writes, [0x0000_0003], "{text}");
            assert_eq!(function.dword, 0x0010_0003, "{text}");
            assert_eq!(
                reset_line(&taken).as_str(),
                format!(
                    "BISMUTH KERNEL NVME RESET ERROR: 0000:00:05.0 {text}; bus mastering \
                     turned off: command=0x3"
                )
            );
        }
        // Found off after a failed reset: not written, and said so.
        let mut fake = Resetting {
            takes: false,
            ..resetting(ENABLED, 1, &[0])
        };
        let mut function = function(0x0003);
        let (taken, order) = take_logged(&mut fake, &mut function, &ticking(100));
        assert!(function_last(&order), "{order:?}");
        assert!(function.writes.is_empty());
        assert_eq!(
            taken.master,
            Ok(Mastering {
                was_on: false,
                command: 0x0003
            })
        );
        assert!(
            reset_line(&taken)
                .as_str()
                .ends_with("the reset did not take; bus mastering was off: command=0x3")
        );
    }

    #[test]
    fn the_wait_takes_its_timeout_from_the_cap_the_controller_gave() {
        // CAP.TO 3, 1.5 s, not QEMU's 15; 1 ms a read of CSTS.
        let cap = QEMU_CAP & !(0xFF << 24) | 3 << 24;
        let mut fake = Resetting {
            cap,
            ..resetting(ENABLED, 1, &[])
        };
        let reached = reached_from(&mut fake);
        assert_eq!(reached.values.capabilities, cap);
        let taken = take(
            &mut fake,
            &mut function(0x0007),
            &reached,
            &ticking(100_000),
        );
        assert_eq!(
            taken.reset,
            Err(ResetError::StillReady {
                csts: 1,
                limit_ms: 1_500,
                wrote: true
            })
        );
        let polls = fake.status_reads() - 1;
        assert!((1_500..=1_501).contains(&polls), "{polls}");
        // CAP.TO 1, 500 ms, and ready clearing at the third read: taken.
        let cap = QEMU_CAP & !(0xFF << 24) | 1 << 24;
        let mut fake = Resetting {
            cap,
            ..resetting(ENABLED, 1, &[1, 1, 0])
        };
        let reached = reached_from(&mut fake);
        let taken = take(
            &mut fake,
            &mut function(0x0007),
            &reached,
            &ticking(100_000),
        );
        assert_eq!(taken.reset.map(|reset| reset.waited_us), Ok(3_000));
    }

    #[test]
    fn turning_bus_mastering_off_can_fail_after_either_outcome() {
        let start = "BISMUTH KERNEL NVME RESET ERROR: 0000:00:05.0 ";
        let not_taking = || Resetting {
            takes: false,
            ..resetting(ENABLED, 1, &[0])
        };
        for (mut fake, mut function, text) in [
            (
                resetting(ENABLED, 1, &[0]),
                Function {
                    takes: false,
                    ..function(0x0007)
                },
                "disabled in 1us; turning bus mastering off: bus mastering did not turn off: \
                 the command register reads 0x7",
            ),
            (
                resetting(ENABLED, 1, &[0]),
                Function {
                    refuse_read: true,
                    ..function(0x0007)
                },
                "disabled in 1us; turning bus mastering off: the register may not be read at 0x4",
            ),
            (
                not_taking(),
                Function {
                    takes: false,
                    ..function(0x0007)
                },
                "CC reads 0x460001 after 0x460000 was written: the reset did not take; turning \
                 bus mastering off: bus mastering did not turn off: the command register \
                 reads 0x7",
            ),
            (
                not_taking(),
                Function {
                    refuse_read: true,
                    ..function(0x0007)
                },
                "CC reads 0x460001 after 0x460000 was written: the reset did not take; turning \
                 bus mastering off: the register may not be read at 0x4",
            ),
        ] {
            let (taken, order) = take_logged(&mut fake, &mut function, &ticking(100));
            assert!(function_last(&order), "{text}: {order:?}");
            assert!(taken.master.is_err(), "{text}");
            assert_eq!(reset_line(&taken).as_str(), format!("{start}{text}"));
        }
    }

    #[test]
    fn the_reset_part_says_what_was_found_and_what_was_done() {
        let start = "BISMUTH KERNEL NVME RESET ERROR: 0000:00:05.0 ";
        let off = "; bus mastering turned off: command=0x3";
        let stuck = "; turning bus mastering off: bus mastering did not turn off: the command \
                     register reads 0x7";
        let before = |fake: Resetting| Resetting {
            after_write: false,
            ..fake
        };
        let mut wrong = Vec::new();
        for (mut fake, takes, text) in [
            // Fatal status after the write: "still" only if it was set as
            // found.
            (
                resetting(ENABLED, 3, &[2]),
                true,
                format!("fatal status still set after CC was written: csts=0x2{off}"),
            ),
            (
                resetting(ENABLED, 1, &[2]),
                true,
                format!("fatal status set after CC was written: csts=0x2{off}"),
            ),
            // Nothing written: found disabled with it set, found disabled
            // and it set at the wait's read, or a reset found under way.
            (
                resetting(DISABLED, 2, &[]),
                true,
                format!("found disabled with fatal status set, CC not written: csts=0x2{off}"),
            ),
            (
                before(resetting(DISABLED, 0, &[0, 2])),
                true,
                format!("found disabled, then fatal status set, CC not written: csts=0x2{off}"),
            ),
            (
                before(resetting(DISABLED, 1, &[1, 2])),
                true,
                format!(
                    "a reset found under way ended with fatal status set, CC not written: \
                     csts=0x2{off}"
                ),
            ),
            // A good reset, bus mastering then not turning off: the kernel's
            // own reset, a controller found disabled (no wait needed), a
            // reset found under way and waited for.
            (
                resetting(ENABLED, 1, &[0]),
                false,
                format!("disabled in 1us{stuck}"),
            ),
            (
                resetting(DISABLED, 0, &[]),
                false,
                format!("found disabled{stuck}"),
            ),
            (
                before(resetting(DISABLED, 1, &[1, 1, 0])),
                false,
                format!("a reset found under way done in 2us{stuck}"),
            ),
        ] {
            let mut function = Function {
                takes,
                ..function(0x0007)
            };
            let (taken, _) = take_logged(&mut fake, &mut function, &ticking(100));
            let line = reset_line(&taken);
            if line.as_str() != format!("{start}{text}") {
                wrong.push(format!(
                    "printed {}\n   wanted {start}{text}",
                    line.as_str()
                ));
            }
        }
        assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
    }
}
