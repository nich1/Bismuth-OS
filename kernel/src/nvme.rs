//! The kernel's first look at an NVMe controller, apart from its mapping
//! and reads (`docs/kernel.md`, "Reaching a device"): which function it is
//! (the first the walk kept of class 01, subclass 08, interface 02), its
//! register block from its first address register once sized, the
//! registers read and in what order, and the line, the none line and each
//! error line; then the reset that takes it from the firmware (CC.EN
//! cleared, CSTS.RDY waited for against the reference clock, within
//! CAP.TO), bus mastering turned off after it whatever it gave (`take`),
//! and its line and error lines; then the bring-up under the kernel's
//! ownership ([`bring_up`]): the admin queue registers written with the
//! kernel's own queues, bus mastering back on with pin interrupts off, the
//! controller enabled, one Identify Controller command sent and its
//! completion polled for against the clock, and its lines; on a failure,
//! the controller reset again and its bus mastering turned off.
//! `kernel/src/storage.rs` takes the steps; the `bismuth-nvme` library
//! decodes every register, gives the values written and keeps the queues'
//! bookkeeping (`bismuth_nvme::queue`).
//!
//! This file has no hardware code, so `xtask` also compiles it on the
//! development machine (with `#[path]`) and runs the tests at the bottom.

// `xtask` tests the decisions; some items only the kernel uses.
#![cfg_attr(test, allow(dead_code))]

use bismuth_nvme::queue::{Pair, Polled, QueueError, Stray};
use bismuth_nvme::{
    Admin, AdminQueues, Capabilities, CommandStatus, Completion, Configuration, ControllerStatus,
    DataPointer, Identify, IdentifyController, PageSize, Queue, TransferLimit, Version, printable,
    register, trim_spaces,
};
use bismuth_pci::Bar;
use bismuth_timers::{Rate, Rounding};

use crate::acpi::Line;
use crate::found::{self, ConfigError, Found, Kept, Mastering, Messages, SizedBar};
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
    /// Writes `value` to the register `offset` bytes into the block:
    /// [`reset`] writes CC; [`bring_up`] writes AQA, ASQ, ACQ and CC, and
    /// the admin queues' two doorbells; `disk::read` the admin queues' and
    /// I/O queue pair 1's doorbells.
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
pub const TIMEOUT_UNIT_MS: u64 = 500;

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

/// The admin submission queue's entries: one frame of 64-byte entries.
pub const SUBMISSION_ENTRIES: u32 = 64;
/// The admin completion queue's entries: one frame of 16-byte entries.
pub const COMPLETION_ENTRIES: u32 = 256;
/// The order the four dwords of a completion entry are read in: DW3,
/// which holds the phase tag, first, then DW0 to DW2. A controller that
/// writes an entry in several writes updates the phase tag in the last
/// (NVM Express 1.4, 4.6), so what is read after a new phase tag is the
/// new entry's. [`read_completion`] reads in this order.
pub const COMPLETION_READ_ORDER: [usize; 4] = [3, 0, 1, 2];

/// The 16 bytes of completion slot `slot` of `memory`, one dword at a
/// time in [`COMPLETION_READ_ORDER`]: DW3, with the phase tag, first, so
/// that an entry the controller is still writing reads as not new, and a
/// new phase tag means the dwords read after it are the new entry's.
pub fn read_completion(memory: &mut impl Queues, slot: u16) -> [u8; 16] {
    let mut entry = [0u8; 16];
    for dword in COMPLETION_READ_ORDER {
        let value = memory.read_completion_dword(slot, dword).to_le_bytes();
        if let Some(bytes) = entry.get_mut(dword * 4..dword * 4 + 4) {
            bytes.copy_from_slice(&value);
        }
    }
    entry
}

/// The memory page the controller is told of (CC.MPS): 4 KiB, a frame.
const PAGE_BYTES: u64 = 4096;

/// The memory of one queue pair the kernel lends the controller: a
/// submission queue and a completion queue, a frame each, 4 KiB,
/// page-aligned and physically contiguous, as the admin queues must be
/// (NVM Express 1.4, 3.1.8, AQA) and an I/O queue created with PC set is
/// (5.3, 5.4). The controller reads the submission queue and writes the
/// completion queue whenever it likes once it is enabled with bus
/// mastering on, so the kernel reaches them only through these methods.
pub trait Queues {
    /// The submission queue's physical address.
    fn submission_queue(&self) -> u64;
    /// The completion queue's physical address.
    fn completion_queue(&self) -> u64;
    /// Writes `entry` into submission slot `slot`; `None`, and nothing
    /// written, if the slot lies outside the queue's frame.
    fn write_submission(&mut self, slot: u16, entry: &[u8; 64]) -> Option<()>;
    /// Dword `dword` (0 to 3) of completion slot `slot`, as one read of
    /// memory the controller may be writing; 0 outside the frame. Which
    /// dword is read when is [`read_completion`]'s decision, not this one's.
    fn read_completion_dword(&mut self, slot: u16, dword: usize) -> u32;
}

/// The memory the kernel lends the controller for the admin queues and
/// one data buffer: three frames, the queues' two ([`Queues`]) and the
/// buffer's, which one PRP entry with offset 0 names whole (4.3).
pub trait AdminMemory: Queues {
    /// The data buffer's physical address.
    fn data_buffer(&self) -> u64;
    /// The data buffer's bytes, in place.
    ///
    /// # Safety
    ///
    /// The controller must not write the buffer while the reference lives:
    /// no command that names it may be outstanding, and none may be sent.
    unsafe fn data(&self) -> &[u8; 4096];
}

/// How far the bring-up got, for what a failure must undo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    /// Nothing that lets the controller act: at most the admin queue
    /// registers written, while it is disabled with bus mastering off.
    Idle,
    /// Bus mastering asked for, the controller not yet enabled.
    Mastering,
    /// CC.EN asked for.
    Enabling,
}

/// The controller enabled with the kernel's admin queues.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Enabled {
    /// The interrupt messages as found: both off.
    pub messages: Messages,
    /// The queues' and the buffer's physical addresses, as ASQ and ACQ read
    /// back and as the Identify command's PRP1 is given.
    pub submission: u64,
    pub completion: u64,
    pub data: u64,
    /// AQA as written and read back.
    pub aqa: u32,
    /// The command register as read back with bus mastering on.
    pub command: u16,
    /// CC as read back after EN was written, and CSTS as the wait last
    /// read it.
    pub cc: u32,
    pub csts: u32,
    /// The wait for ready, rounded up to whole microseconds.
    pub waited_us: u64,
}

/// A way the queues' setup or the enable fails.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnableError {
    /// CAP.BPS is set: the controller supports boot partitions, which the
    /// kernel does not, so nothing was read or written.
    BootPartitions,
    /// CAP.CMBS (`buffer`) or CAP.PMRS (`region`) is set: the controller
    /// supports a controller memory buffer or a persistent memory region,
    /// whose memory space control a Controller Reset does not reset, so
    /// nothing was read or written.
    ControllerMemory { buffer: bool, region: bool },
    /// The configuration space could not be read for the interrupt
    /// messages.
    Messages(ConfigError),
    /// MSI or MSI-X is on, so the controller could send interrupt messages
    /// once it masters the bus: nothing was written.
    MessagesOn(Messages),
    /// CAP's memory pages do not include 4 KiB: smallest and largest, as
    /// powers of two.
    PageSize { min: u8, max: u8 },
    /// CAP does not list the NVM command set (CAP.CSS bit 37).
    CommandSet,
    /// The controller is not idle as the reset should have left it: CSTS
    /// as read, RDY or CFS set (7.6.1, step 2).
    NotIdle(u32),
    /// A register read was refused: the offsets are the kernel's own.
    Read(DeviceError),
    /// A register write was refused, so it was not written.
    Write(DeviceError),
    /// The register at `offset` read `read` after `wrote` was written.
    NotTaken { offset: u64, wrote: u32, read: u32 },
    /// Bus mastering could not be turned on with pin interrupts off.
    Mastering(ConfigError),
    /// The reference clock failed in the wait for ready.
    Clock(TimerError),
    /// Not ready within CAP.TO, `limit_ms`, after EN was set: CSTS as last
    /// read.
    NeverReady { csts: u32, limit_ms: u64 },
    /// Ready, but with fatal status set: CSTS as last read.
    Fatal(u32),
}

/// What the controller says of itself (NVM Express 1.4, Figure 247), its
/// strings as given, untrusted: they are printed trimmed of trailing spaces
/// and with every byte outside 20h to 7Eh (and the double quote) shown as
/// `?` (`bismuth_nvme::printable`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Identity {
    /// MN, bytes 63:24.
    pub model: [u8; 40],
    /// SN, bytes 23:04.
    pub serial: [u8; 20],
    /// FR, bytes 71:64.
    pub firmware: [u8; 8],
    /// NN, bytes 519:516.
    pub namespaces: u32,
    /// MDTS, byte 77, with CAP.MPSMIN.
    pub max_transfer: TransferLimit,
    /// The wait for the completion, from the doorbell's write to the turn
    /// that saw it, rounded up to whole microseconds.
    pub waited_us: u64,
}

/// A way the Identify command fails.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdentifyError {
    /// The pair refused the command (it never does with an empty queue).
    Submit(QueueError),
    /// The entry's slot lay outside the submission queue's frame.
    Slot(u16),
    /// A doorbell's offset does not fit (it always does under 2 MiB).
    Doorbell,
    /// A register read or write was refused.
    Read(DeviceError),
    Write(DeviceError),
    /// The reference clock failed in the wait for the completion.
    Clock(TimerError),
    /// No completion within `limit_ms`; CSTS as last read.
    Timeout {
        csts: u32,
        limit_ms: u64,
    },
    /// Fatal status set while waiting: CSTS as read.
    Fatal(u32),
    /// A new completion entry that is not the command's: what was wrong,
    /// and its SQ identifier, command identifier and SQ head pointer.
    Stray {
        why: Stray,
        queue: u16,
        command: u16,
        head: u16,
    },
    /// The command completed with an error status: SCT, SC, DNR and M.
    Failed {
        code_type: u8,
        code: u8,
        do_not_retry: bool,
        more: bool,
    },
    /// The buffer is shorter than an Identify data structure (it never is:
    /// it is a whole frame).
    Truncated,
    /// The pair still has a command outstanding after the completion: the
    /// buffer may still be written, so it is not read.
    Outstanding(u32),
}

/// The state the controller was left in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Left {
    /// Enabled and ready, with the kernel's admin queues (the submission
    /// queue's tail and head and the completion queue's head at 1, the
    /// phase tag expected 1), bus mastering on, pin interrupts off, no
    /// command outstanding.
    Enabled,
    /// As the reset left it: disabled, bus mastering off; nothing that let
    /// it act was done.
    AsReset,
    /// Never enabled; bus mastering, turned on, turned off again.
    MasteringOff(Result<Mastering, ConfigError>),
    /// Reset again and its bus mastering turned off, as `take` does.
    Disabled {
        reset: Result<Reset, ResetError>,
        master: Result<Mastering, ConfigError>,
    },
}

/// What the bring-up came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BroughtUp {
    pub at: Location,
    pub enabled: Result<Enabled, EnableError>,
    /// The Identify command, if the controller was enabled.
    pub identity: Option<Result<Identity, IdentifyError>>,
    pub left: Left,
    /// The frames in use with the three frames taken.
    pub in_use: u64,
}

/// Brings the controller `reached` describes up under the kernel's
/// ownership and asks it who it is, as the NVM Express 1.4 initialisation
/// has it (7.6.1), from the state [`take`] left: disabled, not ready, bus
/// mastering off.
///
/// 1. Its interrupt messages are read from its capability list and must
///    be off ([`found::messages`]); CAP must allow 4 KiB pages and the NVM
///    command set; CSTS must read RDY 0 and CFS 0 (step 2).
/// 2. AQA, ASQ and ACQ are written with the kernel's queues, each read
///    back (step 3; 3.1.8 to 3.1.10, written only while EN is 0).
/// 3. Bus mastering is turned on, with pin interrupts off
///    ([`found::start_bus_mastering`]): the first point at which every
///    address the controller holds is the kernel's. Before it, ASQ and ACQ
///    named the firmware's queues; nothing after it gives the controller
///    an address but the Identify command's buffer. And before EN, since
///    an enabled controller may reach its admin queues.
/// 4. CC is written with its fields and EN 0 (step 4: round robin, 4 KiB
///    pages, the NVM command set, 64- and 16-byte entries), then with EN
///    1 (step 5), each read back; then CSTS is read until RDY is 1 within
///    CAP.TO by `clock` (step 6; 3.1.6, RDY), fatal status an error.
/// 5. One Identify Controller command (step 7; 5.15, CNS 01h) goes in
///    slot 0 of the submission queue, its buffer the data frame (PRP1,
///    offset 0, one page: 5.15.1, "Data Pointer"), and the tail doorbell is
///    written (3.1.24). The completion queue's head slot is then read until
///    its phase tag is new, CSTS read between for fatal status, within
///    CAP.TO by `clock` (the specification gives a command no bound; the
///    controller's own bound for ready is used); the head doorbell is
///    written with the new head (3.1.25), whatever the entry; the entry
///    must be the command's (`bismuth_nvme::queue::Pair::poll`) and
///    successful. Only then is the buffer read.
///
/// On a failure the controller is left as safe as what was done allows:
/// reset again and bus mastering turned off if EN was written; bus
/// mastering turned off if only that was turned on; nothing more if
/// neither ([`Left`]). The frames stay the controller's for good whatever
/// happens: the caller never frees them.
pub fn bring_up(
    controller: &mut impl Controller,
    config: &mut impl found::Config,
    memory: &mut impl AdminMemory,
    pair: &mut Pair,
    reached: &Reached,
    clock: &impl Clock,
) -> BroughtUp {
    let capabilities = reached.values.capabilities;
    let mut stage = Stage::Idle;
    let enabled = enable(
        controller,
        config,
        &*memory,
        capabilities,
        clock,
        &mut stage,
    );
    let identity = enabled
        .is_ok()
        .then(|| identify(controller, memory, pair, capabilities, clock));
    let failed = enabled.is_err() || matches!(identity, Some(Err(_)));
    let left = if failed {
        leave(controller, config, capabilities, clock, stage)
    } else {
        Left::Enabled
    };
    BroughtUp {
        at: reached.at,
        enabled,
        identity,
        left,
        in_use: 0,
    }
}

/// Undoes what `stage` says was done.
fn leave(
    controller: &mut impl Controller,
    config: &mut impl found::Config,
    capabilities: u64,
    clock: &impl Clock,
    stage: Stage,
) -> Left {
    match stage {
        Stage::Idle => Left::AsReset,
        Stage::Mastering => Left::MasteringOff(found::stop_bus_mastering(config)),
        Stage::Enabling => {
            let reset = reset(controller, capabilities, clock);
            let master = found::stop_bus_mastering(config);
            Left::Disabled { reset, master }
        }
    }
}

/// Writes `value` to the register at `offset` and reads it back.
fn write_checked(
    controller: &mut impl Controller,
    offset: u64,
    value: u32,
) -> Result<(), EnableError> {
    controller
        .write(offset, value)
        .map_err(EnableError::Write)?;
    let read = controller.read(offset).map_err(EnableError::Read)?;
    if read != value {
        return Err(EnableError::NotTaken {
            offset,
            wrote: value,
            read,
        });
    }
    Ok(())
}

/// Steps 1 to 4 of [`bring_up`]; `stage` says how far they got.
fn enable(
    controller: &mut impl Controller,
    config: &mut impl found::Config,
    memory: &impl AdminMemory,
    capabilities: u64,
    clock: &impl Clock,
    stage: &mut Stage,
) -> Result<Enabled, EnableError> {
    let cap = Capabilities::read(capabilities);
    // A controller with boot partitions can copy one into the host buffer
    // BPMBL names (NVM Express 1.4, 3.1.13 to 3.1.15), a read started by a
    // write of BPRSEL that needs no EN. BPMBL is not cleared by a reset the
    // kernel can be sure of making (with EN found 0 the reset writes
    // nothing), so it may still name the firmware's buffer: such a
    // controller is not brought up, and its bus mastering stays off.
    if cap.boot_partitions {
        return Err(EnableError::BootPartitions);
    }
    // A controller memory buffer or a persistent memory region, with its
    // memory space enabled, makes host-supplied addresses inside its range
    // reference the controller's own memory, not host memory (3.1.16,
    // 3.1.23), and neither control register is reset by a Controller Reset
    // (7.3.2): a setting the firmware left would turn ASQ, ACQ or PRP1 into
    // something other than the kernel's frames. The kernel does not read
    // or clear them, so such a controller is not brought up either.
    if cap.memory_buffer || cap.persistent_region {
        return Err(EnableError::ControllerMemory {
            buffer: cap.memory_buffer,
            region: cap.persistent_region,
        });
    }
    let messages = found::messages(config).map_err(EnableError::Messages)?;
    if messages.any_on() {
        return Err(EnableError::MessagesOn(messages));
    }
    let page = PageSize::new(PAGE_BYTES, &cap).map_err(|_| EnableError::PageSize {
        min: cap.min_page_shift,
        max: cap.max_page_shift,
    })?;
    if !cap.nvm_command_set {
        return Err(EnableError::CommandSet);
    }
    let csts = controller
        .read(register::CSTS as u64)
        .map_err(EnableError::Read)?;
    let status = ControllerStatus::read(csts);
    if status.ready || status.fatal {
        return Err(EnableError::NotIdle(csts));
    }
    // The constants are inside 2 to 4096.
    let aqa =
        AdminQueues::new(SUBMISSION_ENTRIES, COMPLETION_ENTRIES).map_or(0, AdminQueues::encode);
    write_checked(controller, register::AQA as u64, aqa)?;
    let (submission, completion) = (memory.submission_queue(), memory.completion_queue());
    for (at, address) in [
        (register::ASQ as u64, submission),
        (register::ACQ as u64, completion),
    ] {
        // Two aligned 32-bit writes, the low half first (section 3 allows
        // aligned 32-bit accesses to every register).
        write_checked(controller, at, address as u32)?;
        write_checked(controller, at + 4, (address >> 32) as u32)?;
    }
    *stage = Stage::Mastering;
    let command = found::start_bus_mastering(config).map_err(EnableError::Mastering)?;
    let configured = Configuration {
        enable: false,
        ..Configuration::nvm(page)
    };
    write_checked(controller, register::CC as u64, configured.encode())?;
    // EN is asked for only once the write is made: a refused write writes
    // nothing, and leaves the controller disabled with bus mastering on,
    // which `leave` turns off again without a reset.
    let enabling = Configuration::nvm(page).encode();
    controller
        .write(register::CC as u64, enabling)
        .map_err(EnableError::Write)?;
    *stage = Stage::Enabling;
    let read = controller
        .read(register::CC as u64)
        .map_err(EnableError::Read)?;
    if read != enabling {
        return Err(EnableError::NotTaken {
            offset: register::CC as u64,
            wrote: enabling,
            read,
        });
    }
    let limit_ms = u64::from(cap.timeout) * TIMEOUT_UNIT_MS;
    let (seen, last) =
        wait_for(controller, clock, limit_ms, true, true).map_err(|error| match error {
            ResetError::Clock { error, .. } => EnableError::Clock(error),
            ResetError::Read(error) => EnableError::Read(error),
            // `wait_for` gives no other.
            _ => EnableError::NeverReady { csts: 0, limit_ms },
        })?;
    let Some(ticks) = seen else {
        return Err(EnableError::NeverReady {
            csts: last,
            limit_ms,
        });
    };
    if ControllerStatus::read(last).fatal {
        return Err(EnableError::Fatal(last));
    }
    Ok(Enabled {
        messages,
        submission,
        completion,
        data: memory.data_buffer(),
        aqa,
        command,
        cc: Configuration::nvm(page).encode(),
        csts: last,
        waited_us: microseconds(clock, ticks),
    })
}

/// `ticks` of `clock`, in whole microseconds rounded up.
fn microseconds(clock: &impl Clock, ticks: u64) -> u64 {
    clock
        .rate()
        .to_nanoseconds(ticks, Rounding::Up)
        .map_or(u64::MAX, |ns| ns.div_ceil(1000))
}

/// What a turn of the wait for the completion found.
enum Seen {
    Entry(Polled),
    Fatal(u32),
    Refused(DeviceError),
}

/// Step 5 of [`bring_up`].
fn identify(
    controller: &mut impl Controller,
    memory: &mut impl AdminMemory,
    pair: &mut Pair,
    capabilities: u64,
    clock: &impl Clock,
) -> Result<Identity, IdentifyError> {
    let cap = Capabilities::read(capabilities);
    let stride = cap.doorbell_stride;
    let doorbell = |kind| {
        register::doorbell(pair.id(), kind, stride)
            .map(|at| at as u64)
            .map_err(|_| IdentifyError::Doorbell)
    };
    let (tail_at, head_at) = (doorbell(Queue::Submission)?, doorbell(Queue::Completion)?);
    let command = Admin::Identify {
        target: Identify::Controller,
        data: DataPointer {
            prp1: memory.data_buffer(),
            prp2: 0,
        },
    }
    .encode();
    let submitted = pair.submit(command).map_err(IdentifyError::Submit)?;
    memory
        .write_submission(submitted.slot, submitted.command.bytes())
        .ok_or(IdentifyError::Slot(submitted.slot))?;
    controller
        .write(tail_at, submitted.tail.into())
        .map_err(IdentifyError::Write)?;
    let limit_ms = u64::from(cap.timeout) * TIMEOUT_UNIT_MS;
    let ns = limit_ms.saturating_mul(1_000_000);
    let limit = clock.rate().to_ticks(ns, Rounding::Up).unwrap_or(u64::MAX);
    let mut tally = Tally::new(clock.counter(), clock.read());
    let mut last = 0;
    let (ticks, seen) = timing::wait(
        &mut tally,
        limit,
        timing::turn_limit(ns),
        || clock.read(),
        || {
            let entry = Completion::from_bytes(read_completion(memory, pair.completion_slot()));
            match pair.poll(entry) {
                Polled::Empty => match controller.read(register::CSTS as u64) {
                    Ok(csts) if ControllerStatus::read(csts).fatal => Some(Seen::Fatal(csts)),
                    Ok(csts) => {
                        last = csts;
                        None
                    }
                    Err(error) => Some(Seen::Refused(error)),
                },
                polled => Some(Seen::Entry(polled)),
            }
        },
        || clock.pause(),
    )
    .map_err(IdentifyError::Clock)?;
    let (posted, stray) = match seen {
        None => {
            return Err(IdentifyError::Timeout {
                csts: last,
                limit_ms,
            });
        }
        Some(Seen::Fatal(csts)) => return Err(IdentifyError::Fatal(csts)),
        Some(Seen::Refused(error)) => return Err(IdentifyError::Read(error)),
        Some(Seen::Entry(Polled::Done(posted))) => (posted, None),
        Some(Seen::Entry(Polled::Stray { posted, why })) => (posted, Some(why)),
        // A turn that finds nothing new goes on waiting.
        Some(Seen::Entry(Polled::Empty)) => {
            return Err(IdentifyError::Timeout {
                csts: last,
                limit_ms,
            });
        }
    };
    // The slot is given back whatever the entry was.
    controller
        .write(head_at, posted.head.into())
        .map_err(IdentifyError::Write)?;
    let completion = posted.completion;
    if let Some(why) = stray {
        return Err(IdentifyError::Stray {
            why,
            queue: completion.submission_queue(),
            command: completion.command_id(),
            head: completion.submission_head(),
        });
    }
    if let CommandStatus::Failure { code_type, code } = completion.status() {
        return Err(IdentifyError::Failed {
            code_type,
            code,
            do_not_retry: completion.do_not_retry(),
            more: completion.more(),
        });
    }
    if pair.outstanding() != 0 {
        return Err(IdentifyError::Outstanding(pair.outstanding()));
    }
    // SAFETY: `data`'s contract is that the controller writes the buffer no
    // more while the reference lives. What the code establishes: the one
    // command that named the buffer, the Identify just sent, is no longer
    // outstanding (the pair matched a completion to it by its identifier
    // and SQ identifier, and holds no command, just checked); no other
    // command, no I/O queue and no interrupt message names the buffer (MSI
    // and MSI-X were found off), and nothing is sent while the reference
    // lives: it ends with this function, which sends nothing more. What it
    // rests on and does not check: that the controller's writes of the
    // command's data reach memory before its write of the completion entry
    // is seen. NVM Express 1.4 does not say so (it defines a completion,
    // 4.6, but not the order of the writes in host memory); it follows
    // from PCI Express's ordering of a device's posted writes, which holds
    // only if the completion entry's write does not carry Relaxed
    // Ordering. The kernel neither reads nor clears the function's Enable
    // Relaxed Ordering bit (ERO, bit 4 of PXDC at PXCAP + 8h, NVM Express
    // 1.4, 2.5.4: set, the function may use Relaxed Ordering for writes
    // that do not need strong ordering), so this is a premise, not a
    // check. Under QEMU it is taken to
    // hold (an emulated device's writes are made in the order its code
    // makes them: from memory, not read in QEMU's source); before a second
    // device or real
    // hardware it is to be settled (`docs/kernel.md`,
    // "Reaching a device", "Memory the controller writes").
    let bytes = unsafe { memory.data() };
    let data = IdentifyController::read(bytes).map_err(|_| IdentifyError::Truncated)?;
    let mut identity = Identity {
        model: [0; 40],
        serial: [0; 20],
        firmware: [0; 8],
        namespaces: data.namespaces(),
        max_transfer: data.max_transfer(&cap),
        waited_us: microseconds(clock, ticks),
    };
    copy(&mut identity.model, data.model_number());
    copy(&mut identity.serial, data.serial_number());
    copy(&mut identity.firmware, data.firmware_revision());
    Ok(identity)
}

/// Copies as much of `from` as fits into `to`.
fn copy(to: &mut [u8], from: &[u8]) {
    for (to, from) in to.iter_mut().zip(from) {
        *to = *from;
    }
}

/// `text`, trimmed of trailing spaces, between double quotes, each byte as
/// `bismuth_nvme::printable` shows it.
fn push_string(line: &mut Line, text: &[u8]) {
    line.push("\"");
    for &byte in trim_spaces(text) {
        let shown = [printable(byte)];
        line.push(core::str::from_utf8(&shown).unwrap_or("?"));
    }
    line.push("\"");
}

/// How many bytes of `text`, trimmed of trailing spaces, `push_string`
/// shows as `?` for a byte it does not print as it is.
fn replaced(text: &[u8]) -> u64 {
    trim_spaces(text)
        .iter()
        .filter(|&&byte| printable(byte) != byte)
        .count() as u64
}

/// `0`, `1` or `none`, for a capability's enable bit.
fn push_message(line: &mut Line, on: Option<bool>) {
    match on {
        Some(on) => line.push_decimal(on.into()),
        None => line.push("none"),
    };
}

/// `BISMUTH KERNEL NVME ENABLE <ssss:bb:dd.f> msi=<0|1|none>
/// msix=<0|1|none> asq=<address> acq=<address> data=<address> aqa=<value>
/// command=<value> cc=<value> ready=<0|1> fatal=<0|1> waited=<n>us
/// in-use=<n>` once the controller is enabled: the interrupt messages as
/// found, the queues' and the buffer's physical addresses, AQA, the command
/// register with bus mastering on, CC and CSTS as read back and the wait
/// for ready, and the frames in use with the three taken. Otherwise
/// `BISMUTH KERNEL NVME ENABLE ERROR: <ssss:bb:dd.f> `, what went wrong,
/// `; ` and the state left.
pub fn enable_line(brought: &BroughtUp) -> Line {
    let enabled = match brought.enabled {
        Ok(enabled) => enabled,
        Err(error) => {
            let mut line = Line::new("BISMUTH KERNEL NVME ENABLE ERROR: ");
            pci::push_location(&mut line, brought.at).push(" ");
            push_enable_reason(&mut line, error);
            push_left(&mut line, brought.left);
            return line;
        }
    };
    let status = ControllerStatus::read(enabled.csts);
    let mut line = Line::new("BISMUTH KERNEL NVME ENABLE ");
    pci::push_location(&mut line, brought.at).push(" msi=");
    push_message(&mut line, enabled.messages.msi);
    line.push(" msix=");
    push_message(&mut line, enabled.messages.msix);
    line.push(" asq=")
        .push_hex(enabled.submission)
        .push(" acq=")
        .push_hex(enabled.completion)
        .push(" data=")
        .push_hex(enabled.data)
        .push(" aqa=")
        .push_hex(enabled.aqa.into())
        .push(" command=")
        .push_hex(enabled.command.into())
        .push(" cc=")
        .push_hex(enabled.cc.into())
        .push(" ready=")
        .push_decimal(status.ready.into())
        .push(" fatal=")
        .push_decimal(status.fatal.into())
        .push(" waited=")
        .push_decimal(enabled.waited_us)
        .push("us in-use=")
        .push_decimal(brought.in_use);
    line
}

/// `BISMUTH KERNEL NVME IDENTIFY <ssss:bb:dd.f> model="<MN>" serial="<SN>"
/// firmware="<FR>" replaced=<n> namespaces=<NN> max-transfer=<bytes|none|2^n>
/// waited=<n>us left=enabled` once the controller has said who it is;
/// otherwise `BISMUTH KERNEL NVME IDENTIFY ERROR: <ssss:bb:dd.f> `, what
/// went wrong, `; ` and the state left. `None` if the command was not sent.
pub fn identify_line(brought: &BroughtUp) -> Option<Line> {
    let identity = match brought.identity? {
        Ok(identity) => identity,
        Err(error) => {
            let mut line = Line::new("BISMUTH KERNEL NVME IDENTIFY ERROR: ");
            pci::push_location(&mut line, brought.at).push(" ");
            push_identify_reason(&mut line, error);
            push_left(&mut line, brought.left);
            return Some(line);
        }
    };
    let mut line = Line::new("BISMUTH KERNEL NVME IDENTIFY ");
    pci::push_location(&mut line, brought.at).push(" model=");
    push_string(&mut line, &identity.model);
    line.push(" serial=");
    push_string(&mut line, &identity.serial);
    line.push(" firmware=");
    push_string(&mut line, &identity.firmware);
    // The bytes of the three strings shown as `?`: none for strings a
    // controller wrote as the specification asks (1.5), and most of them
    // for a buffer it did not write at all (zeros, or what was there), so
    // that a line can be held to text it does not know.
    let shown =
        replaced(&identity.model) + replaced(&identity.serial) + replaced(&identity.firmware);
    line.push(" replaced=")
        .push_decimal(shown)
        .push(" namespaces=")
        .push_decimal(identity.namespaces.into())
        .push(" max-transfer=");
    match identity.max_transfer {
        TransferLimit::None => line.push("none"),
        TransferLimit::Bytes(bytes) => line.push_decimal(bytes),
        TransferLimit::PowerOfTwo(power) => line.push("2^").push_decimal(power.into()),
    };
    line.push(" waited=")
        .push_decimal(identity.waited_us)
        .push("us left=");
    match brought.left {
        Left::Enabled => line.push("enabled"),
        // Not reached: a successful Identify leaves it enabled.
        _ => line.push("?"),
    };
    Some(line)
}

/// Why the three frames for the admin queues and the buffer could not be
/// had. Nothing was written to the controller: it stays as the reset left
/// it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoFrames {
    /// The tracker had no free frame; the frames taken were given back.
    Free,
    /// The frame's word at this address did not read back as 0 after it
    /// was cleared; it and the frames not lent yet were given back, those
    /// lent before it stay in use.
    NotZero(u64),
    /// The admin queues' sizes were refused by the queues' bookkeeping,
    /// before any frame was taken.
    Sizes,
    /// The frame at this address may not be lent as usable memory; it and
    /// the frames not lent yet were given back, those lent stay in use.
    Refused(u64),
}

/// `BISMUTH KERNEL NVME ENABLE ERROR: <ssss:bb:dd.f> ` and why the frames
/// could not be had, then the state left, as the reset left it.
pub fn frames_error_line(at: Location, error: NoFrames) -> Line {
    let mut line = Line::new("BISMUTH KERNEL NVME ENABLE ERROR: ");
    pci::push_location(&mut line, at).push(" ");
    match error {
        NoFrames::Free => line.push("no free frame for its admin queues and buffer"),
        NoFrames::Sizes => line.push("its admin queues' sizes were refused, 64 and 256 entries"),
        NoFrames::NotZero(address) => line
            .push("a frame for its admin queues did not read back as zero at ")
            .push_hex(address),
        NoFrames::Refused(address) => line
            .push("a frame for its admin queues may not be lent at ")
            .push_hex(address),
    };
    push_left(&mut line, Left::AsReset);
    line
}

/// `BISMUTH KERNEL NVME ENABLE ERROR: <ssss:bb:dd.f> not tried: the reset
/// did not leave it disabled with bus mastering off`, when [`take`]'s
/// line was an error line: the controller is left as that line says.
pub fn not_tried_line(at: Location) -> Line {
    let mut line = Line::new("BISMUTH KERNEL NVME ENABLE ERROR: ");
    pci::push_location(&mut line, at)
        .push(" not tried: the reset did not leave it disabled with bus mastering off");
    line
}

/// `; ` and the state `left`, for an error line.
pub fn push_left(line: &mut Line, left: Left) {
    line.push("; ");
    match left {
        Left::Enabled => line.push("left enabled"),
        Left::AsReset => line.push("left disabled, bus mastering off, as the reset left it"),
        Left::MasteringOff(Ok(master)) => line
            .push("left disabled, bus mastering turned off again: command=")
            .push_hex(master.command.into()),
        Left::MasteringOff(Err(error)) => {
            line.push("bus mastering left on: ");
            found::push_reason(line, &error);
            line
        }
        // The second reset found EN 0, as a CC that did not take EN 1 is:
        // nothing written.
        Left::Disabled {
            reset: Ok(Reset { wrote: false, .. }),
            master: Ok(master),
        } => line
            .push("found disabled, CC not written again, bus mastering turned off: command=")
            .push_hex(master.command.into()),
        Left::Disabled {
            reset: Ok(reset),
            master: Ok(master),
        } => line
            .push("reset again in ")
            .push_decimal(reset.waited_us)
            .push("us, bus mastering turned off: command=")
            .push_hex(master.command.into()),
        Left::Disabled {
            reset: Err(_),
            master: Ok(master),
        } => line
            .push("not reset again (see the reset line after), bus mastering turned off: command=")
            .push_hex(master.command.into()),
        Left::Disabled {
            master: Err(error), ..
        } => {
            line.push("bus mastering left on: ");
            found::push_reason(line, &error);
            line
        }
    };
}

/// What went wrong before or in the enable, in words.
fn push_enable_reason(line: &mut Line, error: EnableError) {
    match error {
        EnableError::BootPartitions => {
            line.push(
                "it supports boot partitions, which the kernel does not, so it is not brought up",
            );
        }
        EnableError::ControllerMemory { buffer, region } => {
            line.push(match (buffer, region) {
                (true, true) => "it has a controller memory buffer and persistent memory region",
                (true, false) => "it has a controller memory buffer",
                _ => "it has a persistent memory region",
            })
            .push(" a reset may leave enabled, so it is not brought up");
        }
        EnableError::Messages(error) => {
            line.push("reading its interrupt messages: ");
            found::push_reason(line, &error);
        }
        EnableError::MessagesOn(messages) => {
            line.push("an interrupt message is on, so nothing was written: msi=");
            push_message(line, messages.msi);
            line.push(" msix=");
            push_message(line, messages.msix);
        }
        EnableError::PageSize { min, max } => {
            line.push("its memory pages do not include 4096 bytes: ")
                .push_decimal(1u64.checked_shl(min.into()).unwrap_or(0))
                .push("-")
                .push_decimal(1u64.checked_shl(max.into()).unwrap_or(0));
        }
        EnableError::CommandSet => {
            line.push("it does not support the NVM command set");
        }
        EnableError::NotIdle(csts) => {
            line.push("not idle after the reset: csts=")
                .push_hex(csts.into());
        }
        EnableError::Read(error) => {
            line.push("a register may not be read: ");
            pci::push_device(line, error);
        }
        EnableError::Write(error) => {
            line.push("a register may not be written: ");
            match error {
                // The device area's words say "read" for either.
                DeviceError::Register(offset) => {
                    line.push("the register may not be written at ")
                        .push_hex(offset);
                }
                error => pci::push_device(line, error),
            }
        }
        EnableError::NotTaken {
            offset,
            wrote,
            read,
        } => {
            line.push("the register at ")
                .push_hex(offset)
                .push(" reads ")
                .push_hex(read.into())
                .push(" after ")
                .push_hex(wrote.into())
                .push(" was written");
        }
        EnableError::Mastering(error) => {
            line.push("turning bus mastering on: ");
            found::push_reason(line, &error);
        }
        EnableError::Clock(error) => {
            line.push("CC.EN written; the clock failed: ");
            timing::push_timer_reason(line, error);
        }
        EnableError::NeverReady { csts, limit_ms } => {
            line.push("not ready ")
                .push_decimal(limit_ms)
                .push(" ms after CC.EN was written: csts=")
                .push_hex(csts.into());
        }
        EnableError::Fatal(csts) => {
            line.push("fatal status once ready: csts=")
                .push_hex(csts.into());
        }
    }
}

/// What went wrong with the Identify command, in words.
pub fn push_identify_reason(line: &mut Line, error: IdentifyError) {
    match error {
        IdentifyError::Submit(error) => {
            line.push(match error {
                QueueError::Size => "the queues' sizes were refused",
                QueueError::Full => "the submission queue is full",
                QueueError::Busy => "every command identifier is outstanding",
            });
        }
        IdentifyError::Slot(slot) => {
            line.push("slot ")
                .push_decimal(slot.into())
                .push(" is outside the queue's frame");
        }
        IdentifyError::Doorbell => {
            line.push("a doorbell's offset does not fit");
        }
        IdentifyError::Read(error) => {
            line.push("a register may not be read: ");
            pci::push_device(line, error);
        }
        IdentifyError::Write(error) => {
            line.push("a doorbell may not be written: ");
            match error {
                // The device area's words say "read" for either.
                DeviceError::Register(offset) => {
                    line.push("the register may not be written at ")
                        .push_hex(offset);
                }
                error => pci::push_device(line, error),
            }
        }
        IdentifyError::Clock(error) => {
            line.push("the clock failed: ");
            timing::push_timer_reason(line, error);
        }
        IdentifyError::Timeout { csts, limit_ms } => {
            line.push("no completion within ")
                .push_decimal(limit_ms)
                .push(" ms: csts=")
                .push_hex(csts.into());
        }
        IdentifyError::Fatal(csts) => {
            line.push("fatal status while waiting for its completion: csts=")
                .push_hex(csts.into());
        }
        IdentifyError::Stray {
            why,
            queue,
            command,
            head,
        } => {
            line.push(match why {
                Stray::Queue(_) => "a completion from another queue",
                Stray::Command(_) => "a completion for a command not sent",
                Stray::Head(_) => "a completion past the submission queue's tail",
            })
            .push(": sqid=")
            .push_hex(queue.into())
            .push(" cid=")
            .push_hex(command.into())
            .push(" sqhd=")
            .push_hex(head.into());
        }
        IdentifyError::Failed {
            code_type,
            code,
            do_not_retry,
            more,
        } => {
            line.push("completed with an error: sct=")
                .push_hex(code_type.into())
                .push(" sc=")
                .push_hex(code.into())
                .push(" dnr=")
                .push_decimal(do_not_retry.into())
                .push(" m=")
                .push_decimal(more.into());
        }
        IdentifyError::Truncated => {
            line.push("the buffer is shorter than 4096 bytes");
        }
        IdentifyError::Outstanding(count) => {
            line.push("still outstanding after its completion: ")
                .push_decimal(count.into());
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

    // ---- The bring-up and the Identify command ----

    use std::cell::RefCell;
    use std::rc::Rc;

    /// Where the fake's frames are, as physical addresses.
    const SQ_AT: u64 = 0x0010_5000;
    // Above 4 GiB, so that ACQ's high half is written with more than 0.
    const CQ_AT: u64 = 0x2_0010_6000;
    const DATA_AT: u64 = 0x1_0010_7000;

    /// What the controller does with the Identify command.
    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    enum Answer {
        /// Completes it once the completion slot has been read `after`
        /// times, with status field `status` (SC and SCT, bits 15:1), and
        /// the command identifier, SQ identifier and SQ head pointer given,
        /// or the command's own where `None`.
        Complete {
            after: usize,
            status: u16,
            cid: Option<u16>,
            sqid: u16,
            sqhd: Option<u16>,
        },
        /// Never completes it.
        Never,
        /// Sets fatal status once the completion slot has been read this
        /// many times.
        Fatal(usize),
    }

    const AT_ONCE: Answer = Answer::Complete {
        after: 0,
        status: 0,
        cid: None,
        sqid: 0,
        sqhd: None,
    };

    /// Completes the command successfully once its slot has been read
    /// polls times.
    fn after(polls: usize) -> Answer {
        Answer::Complete {
            after: polls,
            status: 0,
            cid: None,
            sqid: 0,
            sqhd: None,
        }
    }

    /// The controller's registers, which the register side and the memory
    /// side of the fake share.
    struct Shared {
        cap: u64,
        cc: u32,
        aqa: u32,
        asq: u64,
        acq: u64,
        /// CSTS as found, before anything is written.
        found_csts: u32,
        /// Reads of CSTS with EN 1 before RDY reads 1; `None`: never.
        ready_after: Option<usize>,
        ready_reads: usize,
        /// CFS once ready.
        fatal_when_ready: bool,
        fatal: bool,
        /// Registers whose writes are not taken.
        stuck: Option<u64>,
        /// A write of this value to this register refused, or not taken.
        refuse: Option<(u64, u32)>,
        ignore: Option<(u64, u32)>,
        tail_rung: Vec<u32>,
        head_rung: Vec<u32>,
        log: Vec<(char, u64, u32)>,
    }

    fn shared() -> Rc<RefCell<Shared>> {
        Rc::new(RefCell::new(Shared {
            cap: QEMU_CAP,
            cc: 0,
            aqa: 0x0001_0001,
            asq: 0x0E4C_0000,
            acq: 0x0E4C_1000,
            found_csts: 0,
            ready_after: Some(2),
            ready_reads: 0,
            fatal_when_ready: false,
            fatal: false,
            stuck: None,
            refuse: None,
            ignore: None,
            tail_rung: Vec::new(),
            head_rung: Vec::new(),
            log: Vec::new(),
        }))
    }

    /// The register side.
    struct Registers(Rc<RefCell<Shared>>);

    impl Controller for Registers {
        fn read(&mut self, offset: u64) -> Result<u32, DeviceError> {
            let mut s = self.0.borrow_mut();
            let value = match offset {
                0x00 => s.cap as u32,
                0x04 => (s.cap >> 32) as u32,
                0x14 => s.cc,
                0x1C => {
                    let written = s.log.iter().any(|(kind, _, _)| *kind == 'w');
                    if !written {
                        s.found_csts
                    } else if s.cc & 1 == 0 {
                        0
                    } else {
                        s.ready_reads += 1;
                        let ready = s.ready_after.is_some_and(|after| s.ready_reads > after);
                        if ready && s.fatal_when_ready {
                            s.fatal = true;
                        }
                        u32::from(ready) | u32::from(s.fatal) << 1
                    }
                }
                0x24 => s.aqa,
                0x28 => s.asq as u32,
                0x2C => (s.asq >> 32) as u32,
                0x30 => s.acq as u32,
                0x34 => (s.acq >> 32) as u32,
                _ => return Err(DeviceError::Register(offset)),
            };
            s.log.push(('r', offset, value));
            Ok(value)
        }

        fn write(&mut self, offset: u64, value: u32) -> Result<(), DeviceError> {
            let mut s = self.0.borrow_mut();
            if s.refuse == Some((offset, value)) {
                return Err(DeviceError::Register(offset));
            }
            s.log.push(('w', offset, value));
            if s.stuck == Some(offset) || s.ignore == Some((offset, value)) {
                return Ok(());
            }
            let low = |old: u64| old & !0xFFFF_FFFF | u64::from(value);
            let high = |old: u64| old & 0xFFFF_FFFF | u64::from(value) << 32;
            match offset {
                0x14 => {
                    if value & 1 == 0 {
                        s.ready_reads = 0;
                        s.fatal = false;
                    }
                    s.cc = value;
                }
                0x24 => s.aqa = value,
                0x28 => s.asq = low(s.asq),
                0x2C => s.asq = high(s.asq),
                0x30 => s.acq = low(s.acq),
                0x34 => s.acq = high(s.acq),
                0x1000 => s.tail_rung.push(value),
                0x1004 => s.head_rung.push(value),
                _ => return Err(DeviceError::Register(offset)),
            }
            Ok(())
        }
    }

    /// QEMU's Identify Controller data as the library's tests give it:
    /// vendor 1B36, serial `bismuth0`, model `QEMU NVMe Ctrl`, firmware
    /// `1.0`, MDTS 7, 256 namespaces; each string padded with spaces.
    fn identify_data() -> Box<[u8; 4096]> {
        let mut b = Box::new([0u8; 4096]);
        b[0..2].copy_from_slice(&0x1B36u16.to_le_bytes());
        let field = |b: &mut [u8; 4096], at: usize, len: usize, text: &[u8]| {
            b[at..at + len].fill(b' ');
            b[at..at + text.len()].copy_from_slice(text);
        };
        field(&mut b, 4, 20, b"bismuth0");
        field(&mut b, 24, 40, b"QEMU NVMe Ctrl");
        field(&mut b, 64, 8, b"1.0");
        b[77] = 7;
        b[512] = 0x66;
        b[513] = 0x44;
        b[516..520].copy_from_slice(&256u32.to_le_bytes());
        b
    }

    /// The memory side: the three frames, and the controller's processing
    /// of its admin queues, done when the kernel reads the completion slot.
    struct Frames {
        shared: Rc<RefCell<Shared>>,
        sq: Vec<[u8; 64]>,
        cq: Vec<[u8; 16]>,
        data: Box<[u8; 4096]>,
        /// What the controller writes into the buffer.
        answer_data: Box<[u8; 4096]>,
        answer: Answer,
        /// Reads of a completion slot.
        polls: usize,
        /// The controller's own head of the submission queue and tail of
        /// the completion queue.
        sq_head: u32,
        cq_tail: usize,
        /// Commands consumed: their identifier and the PRP1 they named.
        consumed: Vec<(u16, u64)>,
        log: Vec<(char, u16)>,
    }

    fn frames(shared: &Rc<RefCell<Shared>>, answer: Answer) -> Frames {
        Frames {
            shared: Rc::clone(shared),
            sq: vec![[0; 64]; 64],
            cq: vec![[0; 16]; 256],
            data: Box::new([0; 4096]),
            answer_data: identify_data(),
            answer,
            polls: 0,
            sq_head: 0,
            cq_tail: 0,
            consumed: Vec::new(),
            log: Vec::new(),
        }
    }

    impl AdminMemory for Frames {
        fn data_buffer(&self) -> u64 {
            DATA_AT
        }

        unsafe fn data(&self) -> &[u8; 4096] {
            &self.data
        }
    }

    impl Queues for Frames {
        fn submission_queue(&self) -> u64 {
            SQ_AT
        }

        fn completion_queue(&self) -> u64 {
            CQ_AT
        }

        fn write_submission(&mut self, slot: u16, entry: &[u8; 64]) -> Option<()> {
            self.log.push(('s', slot));
            *self.sq.get_mut(usize::from(slot))? = *entry;
            Some(())
        }

        fn read_completion_dword(&mut self, slot: u16, dword: usize) -> u32 {
            let entry = self.cq.get(usize::from(slot)).copied().unwrap_or([0; 16]);
            let value = u32::from_le_bytes(entry[dword * 4..dword * 4 + 4].try_into().unwrap());
            // One poll is one read of DW3, the phase tag's, which the kernel
            // makes first; the controller works between polls.
            if dword != 3 {
                return value;
            }
            self.log.push(('c', slot));
            let polls = self.polls;
            self.polls += 1;
            let (enabled, tail) = {
                let s = self.shared.borrow();
                (s.cc & 1 != 0, s.tail_rung.last().copied().unwrap_or(0))
            };
            // An enabled controller reads what the tail doorbell gave.
            while enabled && self.sq_head != tail {
                let command = bismuth_nvme::Command::from_bytes(self.sq[self.sq_head as usize]);
                self.consumed.push((command.command_id(), command.prp1()));
                self.sq_head = (self.sq_head + 1) % 64;
            }
            match self.answer {
                Answer::Complete {
                    after,
                    status,
                    cid,
                    sqid,
                    sqhd,
                } if polls >= after && self.cq_tail < self.consumed.len() => {
                    let (id, prp1) = self.consumed[self.cq_tail];
                    if prp1 == DATA_AT && status == 0 {
                        self.data.copy_from_slice(&self.answer_data[..]);
                    }
                    let mut entry = [0u8; 16];
                    let sqhd = sqhd.unwrap_or(self.sq_head as u16);
                    entry[8..10].copy_from_slice(&sqhd.to_le_bytes());
                    entry[10..12].copy_from_slice(&sqid.to_le_bytes());
                    entry[12..14].copy_from_slice(&cid.unwrap_or(id).to_le_bytes());
                    entry[14..16].copy_from_slice(&(status << 1 | 1).to_le_bytes());
                    self.cq[self.cq_tail] = entry;
                    self.cq_tail += 1;
                }
                Answer::Fatal(after) if polls >= after => self.shared.borrow_mut().fatal = true,
                _ => {}
            }
            let entry = self.cq.get(usize::from(slot)).copied().unwrap_or([0; 16]);
            u32::from_le_bytes(entry[12..16].try_into().unwrap())
        }
    }

    /// The function after the reset: decoding on, bus mastering off, the
    /// capability list as QEMU's controller has it, MSI-X's control word
    /// `msix`; a write of the command register takes only the bits of
    /// `writable`.
    struct Space {
        command: u16,
        msix: u16,
        writable: u16,
        writes: Vec<u32>,
    }

    fn space() -> Space {
        Space {
            command: 0x0003,
            msix: 0x0040,
            writable: 0x0547,
            writes: Vec::new(),
        }
    }

    impl found::Config for Space {
        fn read(&mut self, offset: u64) -> Result<u32, DeviceError> {
            Ok(match offset {
                0x00 => 0x0010_1B36,
                0x04 => 0x0010_0000 | u32::from(self.command),
                0x08 => 0x0108_0202,
                0x34 => 0x40,
                0x40 => u32::from(self.msix) << 16 | 0x80 << 8 | 0x11,
                0x44 => 0x2000,
                0x48 => 0x3000,
                0x80 => 0x0092_0010,
                _ => 0,
            })
        }

        fn write(&mut self, offset: u64, value: u32) -> Result<(), DeviceError> {
            assert_eq!(offset, 0x04, "only the command register is written");
            assert_eq!(value >> 16, 0, "the status half is written as zeros");
            self.writes.push(value);
            self.command = self.command & !self.writable | value as u16 & self.writable;
            Ok(())
        }
    }

    /// What was reached of a controller with CAP `cap`.
    fn reached_with(cap: u64) -> Reached {
        Reached {
            at: AT,
            bar: QEMU_BAR,
            size: 0x4000,
            values: Values {
                capabilities: cap,
                version: 0x0001_0400,
                configuration: 0,
                status: 0,
            },
            frames: 0,
            in_use: 9,
        }
    }

    /// Brings up a controller whose registers are `shared`, with `answer`,
    /// its function `space`, timed by `clock`.
    fn bring(
        shared: &Rc<RefCell<Shared>>,
        answer: Answer,
        space: &mut Space,
        clock: &Ticking,
    ) -> (BroughtUp, Frames, Pair) {
        let mut memory = frames(shared, answer);
        let mut pair = Pair::new(0, SUBMISSION_ENTRIES, COMPLETION_ENTRIES).unwrap();
        let cap = shared.borrow().cap;
        let brought = bring_up(
            &mut Registers(Rc::clone(shared)),
            space,
            &mut memory,
            &mut pair,
            &reached_with(cap),
            clock,
        );
        (brought, memory, pair)
    }

    /// The register writes the fake saw.
    fn register_writes(shared: &Rc<RefCell<Shared>>) -> Vec<(u64, u32)> {
        shared
            .borrow()
            .log
            .iter()
            .filter(|(kind, _, _)| *kind == 'w')
            .map(|&(_, at, value)| (at, value))
            .collect()
    }

    /// The writes up to and with the enable: AQA, ASQ and ACQ in halves,
    /// CC with its fields, then with EN.
    fn enable_writes() -> Vec<(u64, u32)> {
        vec![
            (0x24, 0x00FF_003F),
            (0x28, SQ_AT as u32),
            (0x2C, 0),
            (0x30, CQ_AT as u32),
            (0x34, 2),
            (0x14, 0x0046_0000),
            (0x14, 0x0046_0001),
        ]
    }

    #[test]
    fn the_controller_is_brought_up_and_says_who_it_is() {
        let shared = shared();
        let mut space = space();
        let clock = ticking(100);
        let (mut brought, memory, pair) = bring(&shared, AT_ONCE, &mut space, &clock);
        assert_eq!(brought.left, Left::Enabled);
        // AQA (256 and 64 entries, zero-based), the queues, CC with its
        // fields and then EN; the tail doorbell with 1, the head doorbell
        // with 1.
        let mut writes = enable_writes();
        writes.extend([(0x1000, 1), (0x1004, 1)]);
        assert_eq!(register_writes(&shared), writes);
        // Bus mastering on with pin interrupts off, once.
        assert_eq!(space.writes, [0x0000_0407]);
        // The command in slot 0: Identify (06h), CNS 01h, identifier 0,
        // PRP1 the buffer, PRP2 0, nothing else.
        assert_eq!(memory.log.first(), Some(&('s', 0)));
        let mut expected = Admin::Identify {
            target: Identify::Controller,
            data: DataPointer {
                prp1: DATA_AT,
                prp2: 0,
            },
        }
        .encode();
        expected.set_command_id(0);
        assert_eq!(memory.sq[0], *expected.bytes());
        assert_eq!(memory.sq[0][0], 0x06);
        assert_eq!(memory.sq[0][40], 0x01);
        assert_eq!(memory.consumed, [(0, DATA_AT)]);
        // The queues' state after: one command in and out.
        assert_eq!(
            (pair.tail(), pair.head(), pair.completion_slot()),
            (1, 1, 1)
        );
        assert_eq!(pair.outstanding(), 0);
        brought.in_use = 12;
        assert_eq!(
            enable_line(&brought).as_str(),
            "BISMUTH KERNEL NVME ENABLE 0000:00:05.0 msi=none msix=0 asq=0x105000 acq=0x200106000 \
             data=0x100107000 aqa=0xff003f command=0x407 cc=0x460001 ready=1 fatal=0 \
             waited=3us in-use=12"
        );
        assert_eq!(
            identify_line(&brought).expect("sent").as_str(),
            "BISMUTH KERNEL NVME IDENTIFY 0000:00:05.0 model=\"QEMU NVMe Ctrl\" \
             serial=\"bismuth0\" firmware=\"1.0\" replaced=0 namespaces=256 max-transfer=524288 \
             waited=1us left=enabled"
        );
    }

    #[test]
    fn every_access_comes_in_the_specifications_order() {
        let shared = shared();
        let order = Order::default();
        let mut space = space();
        let mut memory = frames(&shared, after(2));
        let mut pair = Pair::new(0, SUBMISSION_ENTRIES, COMPLETION_ENTRIES).unwrap();
        let mut registers = Registers(Rc::clone(&shared));
        bring_up(
            &mut Logged {
                inner: &mut registers,
                which: 'c',
                order: &order,
            },
            &mut Logged {
                inner: &mut space,
                which: 'f',
                order: &order,
            },
            &mut memory,
            &mut pair,
            &reached_with(QEMU_CAP),
            &ticking(100),
        );
        let order = order.into_inner();
        let at = |access: (char, char, u64)| {
            order
                .iter()
                .position(|&seen| seen == access)
                .unwrap_or_else(|| panic!("{access:?} not in {order:?}"))
        };
        let master = at(('f', 'w', 0x04));
        // The capability list is read before anything is written.
        assert!(
            order[..64]
                .iter()
                .all(|&(which, kind, _)| which == 'f' && kind == 'r')
        );
        // CSTS read for idle before the queue registers.
        assert!(at(('c', 'r', 0x1C)) < at(('c', 'w', 0x24)));
        // Bus mastering after every queue register is written and read
        // back, and before CC is written.
        for register in [0x24, 0x28, 0x2C, 0x30, 0x34] {
            assert!(at(('c', 'r', register)) < master, "{register:#x}");
        }
        assert!(master < at(('c', 'w', 0x14)));
        // The tail doorbell after ready.
        let ready = order
            .iter()
            .rposition(|&seen| seen == ('c', 'r', 0x1C))
            .unwrap();
        assert!(at(('c', 'w', 0x14)) < at(('c', 'w', 0x1000)));
        assert!(
            ready > at(('c', 'w', 0x1000)),
            "CSTS is read while polling too"
        );
        assert!(at(('c', 'w', 0x1000)) < at(('c', 'w', 0x1004)));
        // The entry is written before the tail doorbell: the memory side's
        // log shows it written once, before any completion slot was read.
        assert_eq!(memory.log[0], ('s', 0));
        assert!(
            memory.log[1..]
                .iter()
                .all(|&(kind, slot)| (kind, slot) == ('c', 0))
        );
    }

    #[test]
    fn a_late_completion_is_waited_for_against_the_clock() {
        let shared = shared();
        let late = after(5_000);

        // 1 us a read of the clock: 5,000 empty turns, CSTS read on each.
        let (brought, memory, _) = bring(&shared, late, &mut space(), &ticking(100));
        let identity = brought.identity.unwrap().unwrap();
        assert_eq!(identity.waited_us, 5_001);
        assert_eq!(memory.polls, 5_001);
        let csts_reads = shared
            .borrow()
            .log
            .iter()
            .filter(|&&(kind, at, _)| kind == 'r' && at == 0x1C)
            .count();
        // One for idle, three for ready, one per empty turn.
        assert_eq!(csts_reads, 1 + 3 + 5_000);
        assert_eq!(brought.left, Left::Enabled);
    }

    #[test]
    fn a_completion_that_never_comes_times_out_and_the_controller_is_reset() {
        let shared = shared();
        let mut space = space();
        // 1 ms a read: CAP.TO's 7,500 ms in about 7,500 turns.
        let (brought, memory, _) = bring(&shared, Answer::Never, &mut space, &ticking(100_000));
        assert_eq!(
            brought.identity,
            Some(Err(IdentifyError::Timeout {
                csts: 1,
                limit_ms: 7_500
            }))
        );
        assert!((7_499..=7_501).contains(&memory.polls), "{}", memory.polls);
        // Reset again (CC written with EN cleared), then bus mastering off:
        // no head doorbell, since nothing came.
        let mut writes = enable_writes();
        writes.extend([(0x1000, 1), (0x14, 0x0046_0000)]);
        assert_eq!(register_writes(&shared), writes);
        assert_eq!(space.writes, [0x0407, 0x0403]);
        let Left::Disabled {
            reset: Ok(reset),
            master: Ok(master),
        } = brought.left
        else {
            panic!("{:?}", brought.left);
        };
        assert!(reset.wrote);
        assert_eq!(master.command, 0x0403);
        assert_eq!(
            identify_line(&brought).unwrap().as_str(),
            format!(
                "BISMUTH KERNEL NVME IDENTIFY ERROR: 0000:00:05.0 no completion within 7500 ms: \
                 csts=0x1; reset again in {}us, bus mastering turned off: command=0x403",
                reset.waited_us
            )
        );
    }

    #[test]
    fn a_completion_with_an_error_is_an_error_and_the_buffer_is_not_read() {
        let shared = shared();
        let mut space = space();
        // Invalid Field in Command (generic, 02h) with DNR (status field bit
        // 15, bit 14 of what is shifted) and M (bit 13 of it).
        let failed = Answer::Complete {
            after: 3,
            status: 0x02 | 1 << 14 | 1 << 13,
            cid: None,
            sqid: 0,
            sqhd: None,
        };
        let (brought, _, _) = bring(&shared, failed, &mut space, &ticking(100));
        assert_eq!(
            brought.identity,
            Some(Err(IdentifyError::Failed {
                code_type: 0,
                code: 2,
                do_not_retry: true,
                more: true
            }))
        );
        // The head doorbell is still written, then the reset.
        let writes = register_writes(&shared);
        assert_eq!(writes[7..], [(0x1000, 1), (0x1004, 1), (0x14, 0x0046_0000)]);
        assert_eq!(space.writes, [0x0407, 0x0403]);
        let line = identify_line(&brought).unwrap();
        assert!(
            line.as_str().starts_with(
                "BISMUTH KERNEL NVME IDENTIFY ERROR: 0000:00:05.0 completed with an error: \
                 sct=0x0 sc=0x2 dnr=1 m=1; reset again in "
            ),
            "{}",
            line.as_str()
        );
        // Command specific, type 1.
        let shared = self::shared();
        let failed = Answer::Complete {
            after: 0,
            status: 1 << 8 | 0x0B,
            cid: None,
            sqid: 0,
            sqhd: None,
        };
        let (brought, _, _) = bring(&shared, failed, &mut self::space(), &ticking(100));
        assert!(matches!(
            brought.identity,
            Some(Err(IdentifyError::Failed {
                code_type: 1,
                code: 0x0B,
                ..
            }))
        ));
    }

    #[test]
    fn a_completion_for_a_command_not_sent_is_an_error() {
        for (cid, sqid, sqhd, why, words) in [
            (
                Some(5),
                0,
                None,
                Stray::Command(5),
                "a completion for a command not sent: sqid=0x0 cid=0x5 sqhd=0x1",
            ),
            (
                None,
                3,
                None,
                Stray::Queue(3),
                "a completion from another queue: sqid=0x3 cid=0x0 sqhd=0x1",
            ),
            (
                None,
                0,
                Some(9),
                Stray::Head(9),
                "a completion past the submission queue's tail: sqid=0x0 cid=0x0 sqhd=0x9",
            ),
        ] {
            let shared = shared();
            let mut space = space();
            let answer = Answer::Complete {
                after: 0,
                status: 0,
                cid,
                sqid,
                sqhd,
            };
            let (brought, _, pair) = bring(&shared, answer, &mut space, &ticking(100));
            let Some(Err(IdentifyError::Stray { why: seen, .. })) = brought.identity else {
                panic!("{:?}", brought.identity);
            };
            assert_eq!(seen, why);
            // Consumed: the head doorbell given the slot back.
            assert_eq!(shared.borrow().head_rung, [1]);
            // The Identify still counts as outstanding, so the buffer was
            // not read; the controller was reset and its bus mastering
            // turned off.
            assert_eq!(pair.outstanding(), 1);
            assert!(matches!(
                brought.left,
                Left::Disabled {
                    reset: Ok(_),
                    master: Ok(_)
                }
            ));
            assert!(
                identify_line(&brought)
                    .unwrap()
                    .as_str()
                    .starts_with(&format!(
                        "BISMUTH KERNEL NVME IDENTIFY ERROR: 0000:00:05.0 {words}; reset again in "
                    ))
            );
        }
    }

    #[test]
    fn fatal_status_while_waiting_is_an_error() {
        let shared = shared();
        let (brought, memory, _) = bring(&shared, Answer::Fatal(10), &mut space(), &ticking(100));
        assert_eq!(brought.identity, Some(Err(IdentifyError::Fatal(3))));
        assert_eq!(memory.polls, 11);
        assert!(matches!(brought.left, Left::Disabled { .. }));
        // Fatal status once ready, before any command.
        let shared = self::shared();
        shared.borrow_mut().fatal_when_ready = true;
        let mut space = space();
        let (brought, memory, _) = bring(&shared, AT_ONCE, &mut space, &ticking(100));
        assert_eq!(brought.enabled, Err(EnableError::Fatal(3)));
        assert_eq!(brought.identity, None);
        assert!(memory.log.is_empty(), "nothing sent");
        assert!(identify_line(&brought).is_none());
        assert_eq!(space.writes, [0x0407, 0x0403]);
        assert!(enable_line(&brought).as_str().starts_with(
            "BISMUTH KERNEL NVME ENABLE ERROR: 0000:00:05.0 fatal status once ready: \
                 csts=0x3; "
        ));
    }

    #[test]
    fn an_interrupt_message_on_stops_everything_before_a_write() {
        for (msix, words) in [(0x8040u16, "msix=1"), (0xC040, "msix=1")] {
            let shared = shared();
            let mut space = Space { msix, ..space() };
            let (brought, memory, _) = bring(&shared, AT_ONCE, &mut space, &ticking(100));
            assert_eq!(
                brought.enabled,
                Err(EnableError::MessagesOn(Messages {
                    msi: None,
                    msix: Some(true)
                }))
            );
            assert!(shared.borrow().log.is_empty(), "the controller untouched");
            assert!(space.writes.is_empty());
            assert!(memory.log.is_empty());
            assert_eq!(brought.left, Left::AsReset);
            assert_eq!(
                enable_line(&brought).as_str(),
                format!(
                    "BISMUTH KERNEL NVME ENABLE ERROR: 0000:00:05.0 an interrupt message is on, \
                     so nothing was written: msi=none {words}; left disabled, bus mastering off, \
                     as the reset left it"
                )
            );
        }
    }

    #[test]
    fn a_controller_without_4_kib_pages_or_the_nvm_command_set_is_not_touched() {
        // MPSMIN 1 (8 KiB), MPSMAX 4.
        let cap = QEMU_CAP & !(0xFF << 48) | 0x41 << 48;
        let shared = shared();
        shared.borrow_mut().cap = cap;
        let (brought, _, _) = bring(&shared, AT_ONCE, &mut space(), &ticking(100));
        assert_eq!(
            brought.enabled,
            Err(EnableError::PageSize { min: 13, max: 16 })
        );
        assert!(register_writes(&shared).is_empty());
        assert!(
            enable_line(&brought)
                .as_str()
                .contains("its memory pages do not include 4096 bytes: 8192-65536; left disabled")
        );
        // MPSMAX below 4 KiB cannot be; CSS without bit 37.
        let shared = self::shared();
        shared.borrow_mut().cap = QEMU_CAP & !(1 << 37);
        let (brought, _, _) = bring(&shared, AT_ONCE, &mut space(), &ticking(100));
        assert_eq!(brought.enabled, Err(EnableError::CommandSet));
        assert!(register_writes(&shared).is_empty());
        assert_eq!(brought.left, Left::AsReset);
    }

    #[test]
    fn a_controller_not_idle_after_the_reset_is_not_touched() {
        for csts in [1, 2, 3] {
            let shared = shared();
            shared.borrow_mut().found_csts = csts;
            let mut space = space();
            let (brought, _, _) = bring(&shared, AT_ONCE, &mut space, &ticking(100));
            assert_eq!(brought.enabled, Err(EnableError::NotIdle(csts)));
            assert!(register_writes(&shared).is_empty());
            assert!(space.writes.is_empty());
            assert_eq!(brought.left, Left::AsReset);
        }
    }

    #[test]
    fn a_queue_register_that_does_not_take_its_value_stops_before_bus_mastering() {
        for (stuck, wrote, read) in [
            (0x24, 0x00FF_003F, 0x0001_0001),
            (0x28, SQ_AT as u32, 0x0E4C_0000),
            (0x30, CQ_AT as u32, 0x0E4C_1000),
        ] {
            let shared = shared();
            shared.borrow_mut().stuck = Some(stuck);
            let mut space = space();
            let (brought, _, _) = bring(&shared, AT_ONCE, &mut space, &ticking(100));
            assert_eq!(
                brought.enabled,
                Err(EnableError::NotTaken {
                    offset: stuck,
                    wrote,
                    read
                })
            );
            // Bus mastering never turned on, so nothing to turn off.
            assert!(space.writes.is_empty());
            assert_eq!(brought.left, Left::AsReset);
        }
        // CC's fields not taken: bus mastering was on, and is turned off.
        let shared = shared();
        shared.borrow_mut().stuck = Some(0x14);
        let mut space = space();
        let (brought, _, _) = bring(&shared, AT_ONCE, &mut space, &ticking(100));
        assert_eq!(
            brought.enabled,
            Err(EnableError::NotTaken {
                offset: 0x14,
                wrote: 0x0046_0000,
                read: 0
            })
        );
        assert_eq!(space.writes, [0x0407, 0x0403]);
        assert_eq!(
            brought.left,
            Left::MasteringOff(Ok(Mastering {
                was_on: true,
                command: 0x0403
            }))
        );
        assert!(enable_line(&brought).as_str().ends_with(
            "the register at 0x14 reads 0x0 after 0x460000 was written; left disabled, \
                 bus mastering turned off again: command=0x403"
        ));
    }

    #[test]
    fn bus_mastering_that_does_not_turn_on_stops_before_the_enable() {
        let shared = shared();
        let mut space = Space {
            writable: 0x0143,
            ..space()
        };
        let (brought, _, _) = bring(&shared, AT_ONCE, &mut space, &ticking(100));
        assert_eq!(
            brought.enabled,
            Err(EnableError::Mastering(ConfigError::NotMastering(0x0003)))
        );
        // CC never written.
        assert!(register_writes(&shared).iter().all(|&(at, _)| at != 0x14));
        assert!(matches!(brought.left, Left::MasteringOff(Ok(_))));
    }

    #[test]
    fn a_controller_never_ready_is_an_error_and_is_left_with_bus_mastering_off() {
        let shared = shared();
        shared.borrow_mut().ready_after = None;
        let mut space = space();
        let (brought, memory, _) = bring(&shared, AT_ONCE, &mut space, &ticking(100_000));
        assert_eq!(
            brought.enabled,
            Err(EnableError::NeverReady {
                csts: 0,
                limit_ms: 7_500
            })
        );
        assert!(memory.log.is_empty());
        // Enabled but not ready may not be reset (clearing EN while RDY is
        // 0 has undefined results), so the second reset waits and fails;
        // bus mastering is turned off all the same.
        assert!(matches!(
            brought.left,
            Left::Disabled {
                reset: Err(ResetError::NeverReady { .. }),
                master: Ok(_)
            }
        ));
        assert_eq!(space.writes, [0x0407, 0x0403]);
        assert!(enable_line(&brought).as_str().ends_with(
            "not ready 7500 ms after CC.EN was written: csts=0x0; not reset again (see the \
             reset line after), bus mastering turned off: command=0x403"
        ));
    }

    #[test]
    fn the_strings_from_the_device_are_trimmed_and_made_printable() {
        let shared = shared();
        let mut memory = frames(&shared, AT_ONCE);
        let data = &mut memory.answer_data;
        data[24..64].fill(b' ');
        data[24..30].copy_from_slice(b"A\"B\x07\xFFC");
        // Spaces inside are kept; a NUL ends nothing.
        data[4..24].copy_from_slice(b"S N\0 1              ");
        data[64..72].copy_from_slice(b"\x7F\x80~ 1.0 ");
        data[77] = 0;
        let mut pair = Pair::new(0, SUBMISSION_ENTRIES, COMPLETION_ENTRIES).unwrap();
        let brought = bring_up(
            &mut Registers(Rc::clone(&shared)),
            &mut space(),
            &mut memory,
            &mut pair,
            &reached_with(QEMU_CAP),
            &ticking(100),
        );
        let line = identify_line(&brought).unwrap();
        assert!(
            line.as_str().contains(
                " model=\"A?B??C\" serial=\"S N? 1\" firmware=\"??~ 1.0\" replaced=6 \
                 namespaces=256 max-transfer=none "
            ),
            "{}",
            line.as_str()
        );
        // A buffer the controller never wrote: all zeros, every byte of the
        // three fields replaced, 40 + 20 + 8; forty question marks it
        // wrote itself are not.
        for (bytes, replaced) in [(0x00u8, 68), (b'?', 0)] {
            let shared = self::shared();
            let mut memory = frames(&shared, AT_ONCE);
            memory.answer_data[4..72].fill(bytes);
            let mut pair = Pair::new(0, SUBMISSION_ENTRIES, COMPLETION_ENTRIES).unwrap();
            let brought = bring_up(
                &mut Registers(Rc::clone(&shared)),
                &mut space(),
                &mut memory,
                &mut pair,
                &reached_with(QEMU_CAP),
                &ticking(100),
            );
            let line = identify_line(&brought).unwrap();
            assert!(
                line.as_str()
                    .contains(&format!(" replaced={replaced} namespaces=")),
                "{}",
                line.as_str()
            );
        }
    }

    #[test]
    fn the_longest_lines_fit() {
        let widest = Location {
            segment: 0xFFFF,
            bus: 0xFF,
            device: 0x1F,
            function: 7,
        };
        let enabled = Enabled {
            messages: Messages {
                msi: Some(false),
                msix: Some(false),
            },
            submission: u64::MAX,
            completion: u64::MAX,
            data: u64::MAX,
            aqa: u32::MAX,
            command: u16::MAX,
            cc: u32::MAX,
            csts: u32::MAX,
            waited_us: u64::MAX,
        };
        let identity = Identity {
            model: [0xFF; 40],
            serial: [0xFF; 20],
            firmware: [0xFF; 8],
            namespaces: u32::MAX,
            max_transfer: TransferLimit::Bytes(u64::MAX),
            waited_us: u64::MAX,
        };
        let brought = BroughtUp {
            at: widest,
            enabled: Ok(enabled),
            identity: Some(Ok(identity)),
            left: Left::Enabled,
            in_use: u64::from(u32::MAX),
        };
        for line in [enable_line(&brought), identify_line(&brought).unwrap()] {
            assert!(line.as_str().len() < Line::CAPACITY, "{}", line.as_str());
        }
        assert!(
            identify_line(&brought)
                .unwrap()
                .as_str()
                .ends_with(" left=enabled")
        );
        let lefts = [
            Left::AsReset,
            Left::MasteringOff(Ok(Mastering {
                was_on: true,
                command: u16::MAX,
            })),
            Left::MasteringOff(Err(ConfigError::StillMastering(u16::MAX))),
            Left::Disabled {
                reset: Ok(Reset {
                    was_cc: u32::MAX,
                    was_csts: u32::MAX,
                    wrote: true,
                    cc: u32::MAX,
                    csts: u32::MAX,
                    waited_us: u64::MAX,
                }),
                master: Ok(Mastering {
                    was_on: true,
                    command: u16::MAX,
                }),
            },
            Left::Disabled {
                reset: Err(ResetError::NotTaken { wrote: 0, read: 0 }),
                master: Ok(Mastering {
                    was_on: true,
                    command: u16::MAX,
                }),
            },
            Left::Disabled {
                reset: Err(ResetError::NotTaken { wrote: 0, read: 0 }),
                master: Err(ConfigError::StillMastering(u16::MAX)),
            },
        ];
        let clock = TimerError::Backwards {
            from: u64::MAX,
            to: u64::MAX,
        };
        let enable_errors = [
            EnableError::Messages(ConfigError::List(bismuth_pci::Error::CapabilityLoop {
                offset: 0xFC,
            })),
            EnableError::MessagesOn(Messages {
                msi: Some(true),
                msix: Some(true),
            }),
            EnableError::PageSize { min: 27, max: 27 },
            EnableError::NotIdle(u32::MAX),
            EnableError::Read(DeviceError::Unaligned(u64::MAX)),
            EnableError::Write(DeviceError::Unaligned(u64::MAX)),
            EnableError::Write(DeviceError::Register(u64::MAX)),
            EnableError::BootPartitions,
            EnableError::ControllerMemory {
                buffer: true,
                region: true,
            },
            EnableError::NotTaken {
                offset: u64::MAX,
                wrote: u32::MAX,
                read: u32::MAX,
            },
            EnableError::Mastering(ConfigError::NotMastering(u16::MAX)),
            EnableError::Clock(clock),
            EnableError::NeverReady {
                csts: u32::MAX,
                limit_ms: 127_500,
            },
            EnableError::Fatal(u32::MAX),
        ];
        let identify_errors = [
            IdentifyError::Read(DeviceError::Unaligned(u64::MAX)),
            IdentifyError::Write(DeviceError::Unaligned(u64::MAX)),
            IdentifyError::Write(DeviceError::Register(u64::MAX)),
            IdentifyError::Clock(clock),
            IdentifyError::Timeout {
                csts: u32::MAX,
                limit_ms: 127_500,
            },
            IdentifyError::Fatal(u32::MAX),
            IdentifyError::Stray {
                why: Stray::Head(u16::MAX),
                queue: u16::MAX,
                command: u16::MAX,
                head: u16::MAX,
            },
            IdentifyError::Failed {
                code_type: 7,
                code: 0xFF,
                do_not_retry: true,
                more: true,
            },
        ];
        for left in lefts {
            for error in enable_errors {
                let line = enable_line(&BroughtUp {
                    enabled: Err(error),
                    identity: None,
                    left,
                    ..brought
                });
                assert!(line.as_str().len() < Line::CAPACITY, "{}", line.as_str());
            }
            for error in identify_errors {
                let line = identify_line(&BroughtUp {
                    identity: Some(Err(error)),
                    left,
                    ..brought
                })
                .unwrap();
                assert!(line.as_str().len() < Line::CAPACITY, "{}", line.as_str());
            }
        }
    }

    #[test]
    fn the_lines_for_no_frames_and_for_a_bring_up_not_tried() {
        let start = "BISMUTH KERNEL NVME ENABLE ERROR: 0000:00:05.0 ";
        assert_eq!(
            frames_error_line(AT, NoFrames::Free).as_str(),
            format!(
                "{start}no free frame for its admin queues and buffer; left disabled, bus \
                 mastering off, as the reset left it"
            )
        );
        assert_eq!(
            frames_error_line(AT, NoFrames::Refused(0x10_5000)).as_str(),
            format!(
                "{start}a frame for its admin queues may not be lent at 0x105000; left \
                 disabled, bus mastering off, as the reset left it"
            )
        );
        assert_eq!(
            frames_error_line(AT, NoFrames::NotZero(0x10_5008)).as_str(),
            format!(
                "{start}a frame for its admin queues did not read back as zero at 0x105008; left \
                 disabled, bus mastering off, as the reset left it"
            )
        );
        assert_eq!(
            frames_error_line(AT, NoFrames::Sizes).as_str(),
            format!(
                "{start}its admin queues' sizes were refused, 64 and 256 entries; left disabled, \
                 bus mastering off, as the reset left it"
            )
        );
        assert_eq!(
            not_tried_line(AT).as_str(),
            format!("{start}not tried: the reset did not leave it disabled with bus mastering off")
        );
    }

    #[test]
    fn the_wait_for_the_completion_ends_at_cap_to_to_the_tick() {
        // CAP.TO 1, 500 ms, is 50,000,000 ticks of the 100 MHz clock, read
        // every 50: the wait reads the completion slot exactly 1,000,000
        // times.
        let shared = shared();
        shared.borrow_mut().cap = QEMU_CAP & !(0xFF << 24) | 1 << 24;
        let (brought, memory, _) = bring(&shared, Answer::Never, &mut space(), &ticking(50));
        assert_eq!(
            brought.identity,
            Some(Err(IdentifyError::Timeout {
                csts: 1,
                limit_ms: 500
            }))
        );
        assert_eq!(memory.polls, 1_000_000);
    }

    #[test]
    fn a_completion_is_read_its_phase_tags_dword_first() {
        // DW3 first, then each of the other three once.
        assert_eq!(COMPLETION_READ_ORDER[0], 3);
        let mut sorted = COMPLETION_READ_ORDER;
        sorted.sort();
        assert_eq!(sorted, [0, 1, 2, 3]);
    }

    /// Completion slot 0 as a controller writes a new entry into it, one
    /// dword after another, DW0 first and DW3, with the phase tag, last (NVM
    /// Express 1.4, 4.6): `before` dwords are written before the kernel's
    /// first read, and `step` more after each of its reads.
    struct Torn {
        old: [u32; 4],
        new: [u32; 4],
        before: usize,
        step: usize,
        reads: usize,
        data: Box<[u8; 4096]>,
    }

    impl Queues for Torn {
        fn submission_queue(&self) -> u64 {
            SQ_AT
        }

        fn completion_queue(&self) -> u64 {
            CQ_AT
        }

        fn write_submission(&mut self, _: u16, _: &[u8; 64]) -> Option<()> {
            None
        }

        fn read_completion_dword(&mut self, slot: u16, dword: usize) -> u32 {
            assert_eq!(slot, 0);
            let written = (self.before + self.reads * self.step).min(4);
            self.reads += 1;
            if dword < written {
                self.new[dword]
            } else {
                self.old[dword]
            }
        }
    }

    #[test]
    fn a_completion_still_being_written_is_never_read_half_new() {
        // The last pass's entry, phase tag 0, and the new one, phase tag 1,
        // every dword different.
        let old = [0x1111_1111, 0x2222_2222, 0x0003_0005, 0x0006_0000];
        let new = [0xAAAA_AAAA, 0xBBBB_BBBB, 0x0000_0001, 0x0001_0000];
        let bytes = |dwords: [u32; 4]| -> [u8; 16] {
            let mut out = [0u8; 16];
            for (at, dword) in dwords.iter().enumerate() {
                out[at * 4..at * 4 + 4].copy_from_slice(&dword.to_le_bytes());
            }
            out
        };
        let mut seen_new = 0;
        for before in 0..=4 {
            for step in 0..=4 {
                let mut torn = Torn {
                    old,
                    new,
                    before,
                    step,
                    reads: 0,
                    data: Box::new([0; 4096]),
                };
                let entry = read_completion(&mut torn, 0);
                assert_eq!(torn.reads, 4, "each dword read once");
                if Completion::from_bytes(entry).phase() {
                    // New by its phase tag: then every dword is the new
                    // entry's.
                    assert_eq!(entry, bytes(new), "before {before}, step {step}");
                    seen_new += 1;
                }
            }
        }
        // Written whole before the first read, it is read new.
        assert!(seen_new >= 5, "{seen_new}");
    }

    #[test]
    fn a_controller_with_boot_partitions_is_not_brought_up() {
        // CAP.BPS, bit 45: BPMBL may still name the firmware's buffer.
        let shared = shared();
        shared.borrow_mut().cap = QEMU_CAP | 1 << 45;
        let mut space = space();
        let (brought, memory, _) = bring(&shared, AT_ONCE, &mut space, &ticking(100));
        assert_eq!(brought.enabled, Err(EnableError::BootPartitions));
        assert_eq!(brought.identity, None);
        assert_eq!(brought.left, Left::AsReset);
        // Nothing written to the controller, nothing read or written of its
        // function (so bus mastering never turned on), nothing sent.
        assert!(register_writes(&shared).is_empty());
        assert!(space.writes.is_empty());
        assert!(memory.log.is_empty());
        assert_eq!(
            enable_line(&brought).as_str(),
            "BISMUTH KERNEL NVME ENABLE ERROR: 0000:00:05.0 it supports boot partitions, which \
             the kernel does not, so it is not brought up; left disabled, bus mastering off, as \
             the reset left it"
        );
        assert!(identify_line(&brought).is_none());
        // Taken from the firmware first, as the kernel does: the reset and
        // its bus mastering off, and after it no write at all.
        let mut fake = resetting(ENABLED, 1, &[1, 0]);
        fake.cap |= 1 << 45;
        let mut function = function(0x0007);
        let (taken, _) = take_logged(&mut fake, &mut function, &ticking(100));
        assert!(taken.reset.is_ok() && taken.master.is_ok());
        let after_reset = function.writes.len();
        let shared = self::shared();
        shared.borrow_mut().cap = fake.cap;
        let mut space = Space {
            command: function.dword as u16,
            ..self::space()
        };
        let (brought, _, _) = bring(&shared, AT_ONCE, &mut space, &ticking(100));
        assert_eq!(brought.enabled, Err(EnableError::BootPartitions));
        assert_eq!(function.writes.len(), after_reset);
        assert!(space.writes.is_empty() && register_writes(&shared).is_empty());
        assert_eq!(space.command & 0x4, 0, "bus mastering stays off");
    }

    #[test]
    fn a_refused_or_ignored_enable_is_worded_for_what_was_written() {
        // The write of CC with EN refused: nothing written, so no second
        // reset, and bus mastering turned off again.
        let shared = shared();
        shared.borrow_mut().refuse = Some((0x14, 0x0046_0001));
        let mut space = space();
        let (brought, _, _) = bring(&shared, AT_ONCE, &mut space, &ticking(100));
        assert_eq!(
            brought.enabled,
            Err(EnableError::Write(DeviceError::Register(0x14)))
        );
        assert!(matches!(brought.left, Left::MasteringOff(Ok(_))));
        assert_eq!(register_writes(&shared).last(), Some(&(0x14, 0x0046_0000)));
        assert_eq!(space.writes, [0x0407, 0x0403]);
        assert!(enable_line(&brought).as_str().ends_with(
            "a register may not be written: the register may not be written at 0x14; left \
             disabled, bus mastering turned off again: command=0x403"
        ));
        // Written but not taken: the second reset finds EN 0 and writes
        // nothing.
        let shared = self::shared();
        shared.borrow_mut().ignore = Some((0x14, 0x0046_0001));
        let mut space = self::space();
        let (brought, _, _) = bring(&shared, AT_ONCE, &mut space, &ticking(100));
        assert!(matches!(
            brought.left,
            Left::Disabled {
                reset: Ok(Reset { wrote: false, .. }),
                master: Ok(_)
            }
        ));
        assert_eq!(register_writes(&shared).last(), Some(&(0x14, 0x0046_0001)));
        assert!(enable_line(&brought).as_str().ends_with(
            "the register at 0x14 reads 0x460000 after 0x460001 was written; found disabled, CC \
             not written again, bus mastering turned off: command=0x403"
        ));
    }

    #[test]
    fn a_refused_doorbell_write_is_worded_as_a_write() {
        let brought = BroughtUp {
            at: AT,
            enabled: Err(EnableError::CommandSet),
            identity: Some(Err(IdentifyError::Write(DeviceError::Register(0x1000)))),
            left: Left::AsReset,
            in_use: 12,
        };
        assert_eq!(
            identify_line(&brought).unwrap().as_str(),
            "BISMUTH KERNEL NVME IDENTIFY ERROR: 0000:00:05.0 a doorbell may not be written: the \
             register may not be written at 0x1000; left disabled, bus mastering off, as the \
             reset left it"
        );
    }

    #[test]
    fn a_controller_with_controller_memory_is_not_brought_up() {
        // CMBS, bit 57, and PMRS, bit 56: their memory space control
        // registers outlast a Controller Reset (7.3.2), and enabled they
        // turn host-supplied addresses into the controller's own memory.
        for (bits, buffer, region, words) in [
            (1u64 << 57, true, false, "it has a controller memory buffer"),
            (1 << 56, false, true, "it has a persistent memory region"),
            (
                1 << 57 | 1 << 56,
                true,
                true,
                "it has a controller memory buffer and persistent memory region",
            ),
        ] {
            let shared = shared();
            shared.borrow_mut().cap = QEMU_CAP | bits;
            let mut space = space();
            let (brought, memory, _) = bring(&shared, AT_ONCE, &mut space, &ticking(100));
            assert_eq!(
                brought.enabled,
                Err(EnableError::ControllerMemory { buffer, region })
            );
            assert_eq!(brought.identity, None);
            assert_eq!(brought.left, Left::AsReset);
            // No register written, no configuration written (bus mastering
            // never turned on), nothing sent.
            assert!(register_writes(&shared).is_empty());
            assert!(space.writes.is_empty());
            assert_eq!(space.command & 0x4, 0);
            assert!(memory.log.is_empty());
            assert_eq!(
                enable_line(&brought).as_str(),
                format!(
                    "BISMUTH KERNEL NVME ENABLE ERROR: 0000:00:05.0 {words} a reset may leave \
                     enabled, so it is not brought up; left disabled, bus mastering off, as the \
                     reset left it"
                )
            );
        }
    }
}
