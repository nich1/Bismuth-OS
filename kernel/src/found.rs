//! What the walk of the PCI buses keeps for the drivers, and what a driver
//! does with a function's configuration space beyond reading its header
//! (`docs/kernel.md`, "Reaching a device"): the functions found, each with
//! where it is, its IDs and its class; the mapping of each bus walked, so
//! that a function's configuration space is reached again without mapping
//! its bus a second time (the device area never gives addresses back, and a
//! bus costs 1 MiB of it); where a function's registers lie in its bus's
//! mapping; the sizing of an address register; memory decoding turned on;
//! and bus mastering turned off. `kernel/src/ecam.rs` gives it the mappings, the reads and the writes;
//! the `bismuth-pci` library decodes the values.
//!
//! The record is bounded and needs no heap: [`MAX_FUNCTIONS`] functions and
//! [`MAX_BUSES`] buses' mappings. The walk goes on past either bound as
//! before, printing every function; what is past it is not kept, and
//! counted ([`not_kept_line`]).
//!
//! This file has no hardware code, so `xtask` also compiles it on the
//! development machine (with `#[path]`) and runs the tests at the bottom.

// `xtask` tests the decisions; some items only the kernel uses.
#![cfg_attr(test, allow(dead_code))]

use bismuth_pci::{Bar, Class, Command, Decoded, Error as ReaderError, Header};

use crate::acpi::Line;
use crate::pci::{self, Function, Location};
use crate::space::DeviceError;

/// The functions the record keeps: the first found, in the walk's order.
pub const MAX_FUNCTIONS: usize = 64;
/// The buses whose mappings the record keeps: the first mapped.
pub const MAX_BUSES: usize = 32;
/// A function's configuration space under ECAM (PCI Express Base
/// Specification, "PCI Express Enhanced Configuration Access Mechanism
/// (ECAM)").
const FUNCTION_BYTES: u64 = 4096;
/// The command register, the low half of the dword at 0x04, the status
/// register the high half (PCI Local Bus Specification 3.0, "Configuration
/// Space Organization").
const COMMAND: u64 = 0x04;
/// The first address register of a header type 0 (the same, "Base
/// Addresses"); there are six, a dword each.
const FIRST_BAR: u64 = 0x10;
const BAR_SLOTS: u8 = 6;

/// A function the walk found and followed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Found {
    pub at: Location,
    pub vendor: u16,
    pub device: u16,
    pub class: Class,
}

/// The functions kept, in the order found.
pub struct Functions {
    kept: [Option<Found>; MAX_FUNCTIONS],
    /// Functions found past [`MAX_FUNCTIONS`].
    pub not_kept: u64,
}

/// One bus's mapping, `space`, and which bus it is.
struct Bus<B> {
    segment: u16,
    bus: u8,
    space: B,
}

/// The buses' mappings kept, and the one the walk reads now.
pub struct Buses<B> {
    kept: [Option<Bus<B>>; MAX_BUSES],
    /// A bus mapped past [`MAX_BUSES`]: read while the walk is on it, then
    /// replaced by the next such bus. Its mapping is not dropped from the
    /// device area (nothing is), only no longer reachable.
    spare: Option<Bus<B>>,
    /// Which was added last: an index into `kept`, or [`MAX_BUSES`] for
    /// the spare.
    last: Option<usize>,
    /// Buses mapped past [`MAX_BUSES`].
    pub not_kept: u64,
}

/// What the walk keeps: the functions and the buses' mappings, apart so
/// that the walk's reads and its report of each function can fill them
/// side by side.
pub struct Kept<B> {
    pub functions: Functions,
    pub buses: Buses<B>,
}

impl<B> Kept<B> {
    /// Nothing kept yet.
    pub const fn new() -> Kept<B> {
        Kept {
            functions: Functions {
                kept: [None; MAX_FUNCTIONS],
                not_kept: 0,
            },
            buses: Buses {
                kept: [const { None }; MAX_BUSES],
                spare: None,
                last: None,
                not_kept: 0,
            },
        }
    }

    /// The functions kept, in the order found.
    pub fn functions(&self) -> impl Iterator<Item = &Found> {
        self.functions.kept.iter().flatten()
    }

    /// The mapping of the bus the function at `at` is on, if it was kept.
    pub fn bus(&self, at: Location) -> Option<&B> {
        self.buses
            .kept
            .iter()
            .flatten()
            .find(|bus| bus.segment == at.segment && bus.bus == at.bus)
            .map(|bus| &bus.space)
    }
}

impl Functions {
    /// Keeps `function`, which the walk found and follows, if there is room;
    /// otherwise counts it.
    pub fn add(&mut self, function: &Function) {
        let Some(header) = Header::read(&function.bytes).ok().flatten() else {
            return;
        };
        let found = Found {
            at: function.at,
            vendor: header.vendor_id(),
            device: header.device_id(),
            class: header.class(),
        };
        match self.kept.iter_mut().find(|slot| slot.is_none()) {
            Some(slot) => *slot = Some(found),
            None => self.not_kept += 1,
        }
    }
}

impl<B> Buses<B> {
    /// Keeps `space`, the mapping of bus `bus` of `segment`, if there is
    /// room, or else holds it as the spare; either way it is the one
    /// [`Buses::last`] gives until the next is added.
    pub fn add(&mut self, segment: u16, bus: u8, space: B) {
        let bus = Bus {
            segment,
            bus,
            space,
        };
        match self.kept.iter().position(Option::is_none) {
            Some(free) => {
                if let Some(slot) = self.kept.get_mut(free) {
                    *slot = Some(bus);
                }
                self.last = Some(free);
            }
            None => {
                self.spare = Some(bus);
                self.last = Some(MAX_BUSES);
                self.not_kept += 1;
            }
        }
    }

    /// The mapping added last.
    pub fn last(&self) -> Option<&B> {
        let last = match self.last? {
            MAX_BUSES => self.spare.as_ref(),
            index => self.kept.get(index)?.as_ref(),
        };
        last.map(|bus| &bus.space)
    }
}

/// `BISMUTH KERNEL PCI NOT KEPT functions=<n> buses=<n>`, with the bounds,
/// when the walk found more than the record keeps; `None` otherwise.
pub fn not_kept_line<B>(kept: &Kept<B>) -> Option<Line> {
    let (functions, buses) = (kept.functions.not_kept, kept.buses.not_kept);
    if functions == 0 && buses == 0 {
        return None;
    }
    let mut line = Line::new("BISMUTH KERNEL PCI NOT KEPT functions=");
    line.push_decimal(functions)
        .push(" buses=")
        .push_decimal(buses)
        .push(": the walk keeps the first ")
        .push_decimal(MAX_FUNCTIONS as u64)
        .push(" functions and the first ")
        .push_decimal(MAX_BUSES as u64)
        .push(" buses' mappings");
    Some(line)
}

/// Where the 32-bit register `offset` bytes into the configuration space of
/// the function at `at` lies in its bus's mapping: refused with
/// [`DeviceError::Register`] unless its four bytes lie inside the
/// function's 4 KiB. The mapping's own checks (inside the bus, aligned at
/// its address) still apply to the result.
pub fn offset_in_bus(at: Location, offset: u64) -> Result<u64, DeviceError> {
    offset
        .checked_add(4)
        .filter(|&end| end <= FUNCTION_BYTES)
        .ok_or(DeviceError::Register(offset))?;
    let function = u64::from(at.device) * 8 + u64::from(at.function);
    Ok(function * FUNCTION_BYTES + offset)
}

/// One function's configuration space, a 32-bit register at a time.
pub trait Config {
    /// The register `offset` bytes in.
    fn read(&mut self, offset: u64) -> Result<u32, DeviceError>;
    /// Writes `value` to the register `offset` bytes in.
    fn write(&mut self, offset: u64, value: u32) -> Result<(), DeviceError>;
}

/// A way sizing an address register, turning on memory decoding or turning
/// off bus mastering fails.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigError {
    /// A configuration read at an offset chosen by the kernel was refused.
    Read(DeviceError),
    /// A configuration write at an offset chosen by the kernel was refused.
    Write(DeviceError),
    /// There is no address register in this slot: a header type 0 has six.
    NoSlot(u8),
    /// The register in this slot is the low half of a 64-bit one, and it is
    /// the last slot, so there is no high half.
    WideInLastSlot(u8),
    /// The values read back after all ones were written, which the reader
    /// refused as a size (for example a 64-bit register whose high bits are
    /// hard-wired to zero). The register was restored first.
    Size {
        error: ReaderError,
        low: u32,
        high: u32,
    },
    /// The register at `offset` read `read` after `wrote` was written back:
    /// the device did not take its value back. Only the command register
    /// is refused this way; an address register is refused with
    /// [`ConfigError::DecodingLeftOff`].
    NotRestored { offset: u64, wrote: u32, read: u32 },
    /// The address register half at `offset` did not read `wrote` after the
    /// sizing, which put it back: it read `read`, or reading it was refused
    /// (`None`). It may hold the all-ones read-back, so the command register
    /// was written back with memory and I/O decoding left off, its other
    /// bits as found.
    DecodingLeftOff {
        offset: u64,
        wrote: u32,
        read: Option<u32>,
    },
    /// Memory or I/O decoding did not turn off for the sizing: the command
    /// register read this after it was written. The address register was
    /// not written, and the command register was written back.
    StillDecoding(u16),
    /// Memory decoding did not turn on: the command register read this
    /// after it was written.
    DecodingOff(u16),
    /// Bus mastering did not turn off: the command register read this
    /// after it was written.
    StillMastering(u16),
    /// Bus mastering did not turn on, or pin interrupts did not turn off:
    /// the command register read this after it was written with both.
    NotMastering(u16),
    /// The function's first 256 bytes read as no function (vendor ID
    /// 0xFFFF), or as a header too short to hold a capability list.
    NoHeader,
    /// Its capability list was refused by the reader.
    List(ReaderError),
}

fn read(config: &mut impl Config, offset: u64) -> Result<u32, ConfigError> {
    config.read(offset).map_err(ConfigError::Read)
}

fn write(config: &mut impl Config, offset: u64, value: u32) -> Result<(), ConfigError> {
    config.write(offset, value).map_err(ConfigError::Write)
}

/// An address register sized, and how it was found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SizedBar {
    /// Its slot, 0 to 5.
    pub slot: u8,
    /// As the firmware left it, decoded; a 64-bit one with its high half.
    pub bar: Bar,
    /// The bytes it decodes; `None` if it is not implemented.
    pub size: Option<u64>,
    /// The command register as found, and as left.
    pub command: u16,
}

/// The command register as a dword to write: the status register above it
/// written as zeros, which changes none of its bits, since they are cleared
/// by writing ones (PCI Local Bus Specification 3.0, "Device Status").
fn command_dword(command: u16) -> u32 {
    u32::from(command)
}

/// Sizes the address register in `slot` of a header type 0 the way the
/// PCI Local Bus Specification 3.0 requires ("Base Addresses", the sizing
/// of a register, and its implementation note): memory and I/O decoding
/// turned off in the command register first, so that the register's
/// passing values decode nothing; all ones written to it, and to its high
/// half for a 64-bit one; both read back; the value put back, the high half
/// too; each half read back again; only then the command register as it
/// was, read back too. Each is refused unless it holds what was written
/// back, and a half that does not leaves decoding off
/// ([`ConfigError::DecodingLeftOff`]). The size comes from the values read
/// with all ones, through `bismuth_pci::bar_size`. Whatever fails after
/// decoding was turned off, the register is still put back first, and the
/// command register too once both halves read as found.
pub fn size_bar(config: &mut impl Config, slot: u8) -> Result<SizedBar, ConfigError> {
    if slot >= BAR_SLOTS {
        return Err(ConfigError::NoSlot(slot));
    }
    let low_at = FIRST_BAR + 4 * u64::from(slot);
    let high_at = low_at + 4;
    let command = read(config, COMMAND)? as u16;
    let low = read(config, low_at)?;
    // Bits 2:1 of a memory register, 10 for 64 bits ("Base Addresses");
    // the type bits are read-only, so the value found says.
    let wide = low & 0x7 == 0x4;
    if wide && slot == BAR_SLOTS - 1 {
        return Err(ConfigError::WideInLastSlot(slot));
    }
    let high = if wide { read(config, high_at)? } else { 0 };
    let off = command & !(Command::IO_SPACE | Command::MEMORY_SPACE);
    write(config, COMMAND, command_dword(off))?;
    let now = match read(config, COMMAND) {
        Ok(now) => now as u16,
        Err(error) => {
            write(config, COMMAND, command_dword(command))?;
            return Err(error);
        }
    };
    if now & (Command::IO_SPACE | Command::MEMORY_SPACE) != 0 {
        write(config, COMMAND, command_dword(command))?;
        return Err(ConfigError::StillDecoding(now));
    }
    let probed = probe(config, (low_at, low), wide.then_some((high_at, high)));
    // Each half read back before decoding comes back on: whatever the probe
    // gave, decoding is turned on again only over a register shown to hold
    // what it held.
    let mut put_back = held(config, low_at, low);
    if wide && put_back.is_ok() {
        put_back = held(config, high_at, high);
    }
    if let Err(error) = put_back {
        write(config, COMMAND, command_dword(off))?;
        return Err(error);
    }
    write(config, COMMAND, command_dword(command))?;
    check(config, COMMAND, command.into(), 0xFFFF)?;
    let (low_back, high_back) = probed?;
    let size = bismuth_pci::bar_size(low_back, high_back).map_err(|error| ConfigError::Size {
        error,
        low: low_back,
        high: high_back,
    })?;
    Ok(SizedBar {
        slot,
        bar: Bar::decode(low, high),
        size,
        command,
    })
}

/// Writes all ones to the register at `low.0`, and to `high.0` if given,
/// reads both back, then writes back what each held, in that order: every
/// register an all-ones write reached is written back, whatever failed.
/// Gives the values read back, the high one 0 without a high half.
fn probe(
    config: &mut impl Config,
    low: (u64, u32),
    high: Option<(u64, u32)>,
) -> Result<(u32, u32), ConfigError> {
    let wrote_low = write(config, low.0, u32::MAX);
    // `None` when there is no high half or the low half's write failed.
    let wrote_high = match (high, wrote_low) {
        (Some((at, _)), Ok(())) => Some(write(config, at, u32::MAX)),
        _ => None,
    };
    let read = wrote_low
        .and(wrote_high.unwrap_or(Ok(())))
        .and_then(|()| read_back(config, low.0, high.map(|(at, _)| at)));
    let put_low = match wrote_low {
        Ok(()) => write(config, low.0, low.1),
        Err(_) => Ok(()),
    };
    let put_high = match (high, wrote_high) {
        (Some((at, value)), Some(Ok(()))) => write(config, at, value),
        _ => Ok(()),
    };
    let read = read?;
    put_low?;
    put_high?;
    Ok(read)
}

/// The register at `low`, and at `high` if given (0 otherwise).
fn read_back(
    config: &mut impl Config,
    low: u64,
    high: Option<u64>,
) -> Result<(u32, u32), ConfigError> {
    let low = read(config, low)?;
    let high = match high {
        Some(at) => read(config, at)?,
        None => 0,
    };
    Ok((low, high))
}

/// Refused with [`ConfigError::DecodingLeftOff`] unless the address
/// register half at `offset` reads `wrote`; its `read` is `None` if the
/// read is refused.
fn held(config: &mut impl Config, offset: u64, wrote: u32) -> Result<(), ConfigError> {
    match config.read(offset) {
        Ok(read) if read == wrote => Ok(()),
        read => Err(ConfigError::DecodingLeftOff {
            offset,
            wrote,
            read: read.ok(),
        }),
    }
}

/// Refused unless the bits of `mask` of the register at `offset` read as
/// `wrote` does.
fn check(config: &mut impl Config, offset: u64, wrote: u32, mask: u32) -> Result<(), ConfigError> {
    let read = read(config, offset)?;
    if read & mask != wrote & mask {
        return Err(ConfigError::NotRestored {
            offset,
            wrote,
            read: read & mask,
        });
    }
    Ok(())
}

/// Whether memory decoding was already on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decoding {
    WasOn,
    TurnedOn,
}

/// Turns memory decoding on in the command register (bit 1, "Device
/// Control"), leaving every other bit as it is, and reads it back; if it
/// was on already, nothing is written. Bus mastering and I/O decoding are
/// not touched.
pub fn enable_memory(config: &mut impl Config) -> Result<Decoding, ConfigError> {
    let command = Command(read(config, COMMAND)? as u16);
    if command.has(Command::MEMORY_SPACE) {
        return Ok(Decoding::WasOn);
    }
    write(
        config,
        COMMAND,
        command_dword(command.0 | Command::MEMORY_SPACE),
    )?;
    let now = read(config, COMMAND)? as u16;
    if !Command(now).has(Command::MEMORY_SPACE) {
        return Err(ConfigError::DecodingOff(now));
    }
    Ok(Decoding::TurnedOn)
}

/// The command register once bus mastering is off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mastering {
    /// Whether bus mastering was on before.
    pub was_on: bool,
    /// The command register as it reads after.
    pub command: u16,
}

/// Turns bus mastering off in the command register (bit 2, "Device
/// Control"; NVM Express 1.4, 2.1.2, "Offset 04h: CMD - Command": cleared,
/// the controller may issue no memory or I/O request), leaving every other
/// bit as it is, and reads it back; if it was off already, nothing is
/// written. Decoding is not touched, so the function's registers still
/// answer.
pub fn stop_bus_mastering(config: &mut impl Config) -> Result<Mastering, ConfigError> {
    let command = Command(read(config, COMMAND)? as u16);
    if !command.has(Command::BUS_MASTER) {
        return Ok(Mastering {
            was_on: false,
            command: command.0,
        });
    }
    write(
        config,
        COMMAND,
        command_dword(command.0 & !Command::BUS_MASTER),
    )?;
    let now = read(config, COMMAND)? as u16;
    if Command(now).has(Command::BUS_MASTER) {
        return Err(ConfigError::StillMastering(now));
    }
    Ok(Mastering {
        was_on: true,
        command: now,
    })
}

/// Turns bus mastering on (bit 2) and pin interrupts off (Interrupt
/// Disable, bit 10) in the command register with one write, every other
/// bit as read and the status half as zeros, and reads it back: refused
/// with [`ConfigError::NotMastering`] unless both read as written. With
/// bus mastering on the function may issue memory and I/O requests of its
/// own (NVM Express 1.4, 2.1.2, "Offset 04h: CMD - Command", BME); with
/// Interrupt Disable set it may not assert its INTx# pin (the same, ID),
/// which does nothing to MSI or MSI-X, so the caller checks those are off
/// first ([`messages`]). Gives the command register as read back.
pub fn start_bus_mastering(config: &mut impl Config) -> Result<u16, ConfigError> {
    let wanted = Command::BUS_MASTER | Command::INTERRUPT_DISABLE;
    let command = read(config, COMMAND)? as u16;
    write(config, COMMAND, command_dword(command | wanted))?;
    let now = read(config, COMMAND)? as u16;
    if now & wanted != wanted {
        return Err(ConfigError::NotMastering(now));
    }
    Ok(now)
}

/// Whether a function's interrupt messages are on: MSI's enable bit and
/// MSI-X's, each `None` when its capability is not in the list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Messages {
    /// MSI (capability 05h), message control bit 0, of any of them.
    pub msi: Option<bool>,
    /// MSI-X (capability 11h), message control bit 15.
    pub msix: Option<bool>,
}

impl Messages {
    /// Whether either is on.
    pub fn any_on(self) -> bool {
        self.msi == Some(true) || self.msix == Some(true)
    }
}

/// Reads the function's first 256 bytes, a dword at a time (only reads,
/// none of which changes anything in a function's header or capability
/// structures), and from its capability list, as the `bismuth-pci` reader
/// walks it, whether MSI and MSI-X are on (PCI Local Bus Specification
/// 3.0, "MSI Capability Structure" and "MSI-X Capability and Table
/// Structure", read here from memory: the enable bits are bit 0 and bit 15
/// of the message control register). Every capability of each kind
/// counts: any one enabled is on. Nothing is written.
pub fn messages(config: &mut impl Config) -> Result<Messages, ConfigError> {
    let mut bytes = [0u8; 256];
    for (at, dword) in (0u64..).step_by(4).zip(bytes.chunks_exact_mut(4)) {
        dword.copy_from_slice(&read(config, at)?.to_le_bytes());
    }
    let header = Header::read(&bytes)
        .ok()
        .flatten()
        .ok_or(ConfigError::NoHeader)?;
    let mut messages = Messages {
        msi: None,
        msix: None,
    };
    for capability in header.capabilities().map_err(ConfigError::List)? {
        match capability.decoded {
            Decoded::Msi(msi) => {
                messages.msi = Some(messages.msi == Some(true) || msi.enabled);
            }
            Decoded::MsiX(msix) => {
                messages.msix = Some(messages.msix == Some(true) || msix.enabled);
            }
            _ => {}
        }
    }
    Ok(messages)
}

/// Adds what went wrong to `line`.
pub fn push_reason(line: &mut Line, error: &ConfigError) {
    match *error {
        ConfigError::Read(error @ DeviceError::Register(_)) => pci::push_device(line, error),
        ConfigError::Write(DeviceError::Register(offset)) => {
            line.push("the register may not be written at ")
                .push_hex(offset);
        }
        ConfigError::Read(error) => {
            line.push("configuration read failed: ");
            pci::push_device(line, error);
        }
        ConfigError::Write(error) => {
            line.push("configuration write failed: ");
            pci::push_device(line, error);
        }
        ConfigError::NoSlot(slot) => {
            line.push("there is no address register in slot ")
                .push_decimal(slot.into());
        }
        ConfigError::WideInLastSlot(slot) => {
            line.push("a 64-bit address register in its last slot, ")
                .push_decimal(slot.into());
        }
        ConfigError::Size { error, low, high } => {
            line.push(match error {
                ReaderError::ReservedWidth => "the address register has a reserved width",
                _ => "the address register's read-back is not a size",
            })
            .push(": low=")
            .push_hex(low.into())
            .push(" high=")
            .push_hex(high.into());
        }
        ConfigError::NotRestored {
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
                .push(" was written back");
        }
        ConfigError::DecodingLeftOff {
            offset,
            wrote,
            read,
        } => {
            line.push("the register at ").push_hex(offset);
            match read {
                Some(read) => {
                    line.push(" reads ")
                        .push_hex(read.into())
                        .push(" after ")
                        .push_hex(wrote.into())
                        .push(" was written back");
                }
                None => {
                    line.push(" may not be read back after ")
                        .push_hex(wrote.into())
                        .push(" was written back");
                }
            }
            line.push(", so memory and I/O decoding were left off");
        }
        ConfigError::StillDecoding(now) => {
            line.push("decoding did not turn off for the sizing: the command register reads ")
                .push_hex(now.into());
        }
        ConfigError::DecodingOff(now) => {
            line.push("memory decoding did not turn on: the command register reads ")
                .push_hex(now.into());
        }
        ConfigError::StillMastering(now) => {
            line.push("bus mastering did not turn off: the command register reads ")
                .push_hex(now.into());
        }
        ConfigError::NotMastering(now) => {
            line.push(
                "bus mastering did not turn on with pin interrupts off: the command register reads ",
            )
            .push_hex(now.into());
        }
        ConfigError::NoHeader => {
            line.push("its configuration space reads as no function");
        }
        ConfigError::List(error) => {
            line.push("its capability list is refused");
            let at = match error {
                ReaderError::CapabilityInHeader { offset }
                | ReaderError::CapabilityPastEnd { offset }
                | ReaderError::CapabilityTooShort { offset }
                | ReaderError::CapabilityLoop { offset } => Some(offset),
                _ => None,
            };
            if let Some(at) = at {
                line.push(" at ").push_hex(at as u64);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bismuth_pci::Width;
    use std::collections::BTreeMap;

    /// The command register's offset, written out rather than taken from
    /// the code under test.
    const COMMAND_AT: u64 = 0x04;

    /// A register of the fake function: the bits writes reach, the bits
    /// that read as fixed values, and its value.
    #[derive(Clone, Copy)]
    struct Register {
        writable: u32,
        fixed: u32,
        value: u32,
    }

    /// One function's configuration space: the command and status
    /// registers at 0x04 (the status bits cleared by writing ones), and
    /// address registers with the bits each implements. Records every
    /// access, and fails the test if an address register is written with
    /// memory or I/O decoding on.
    struct Fake {
        registers: BTreeMap<u64, Register>,
        /// Command in the low half, status in the high half.
        command: u32,
        command_writable: u32,
        log: Vec<(char, u64, u32)>,
        /// An offset whose writes after the first are ignored: a device
        /// that does not take its value back.
        sticky: Option<u64>,
        written: Vec<u64>,
        /// An offset whose reads and writes are refused.
        refuse: Option<(char, u64)>,
    }

    /// A memory register decoding `size` bytes at `base` (bits 3:0 its
    /// type: 0 32-bit, 4 64-bit, 8 prefetchable), and for 64 bits its high
    /// half with `high_writable` bits.
    fn memory_bar(size: u64, base: u64, kind: u32) -> Register {
        Register {
            writable: !(size as u32 - 1) & !0xF,
            fixed: kind,
            value: base as u32 & !0xF | kind,
        }
    }

    fn high_half(writable: u32, base: u64) -> Register {
        Register {
            writable,
            fixed: 0,
            value: (base >> 32) as u32,
        }
    }

    impl Fake {
        fn new(command: u16, bars: &[(u8, Register)]) -> Fake {
            Fake {
                registers: bars
                    .iter()
                    .map(|&(slot, r)| (0x10 + 4 * u64::from(slot), r))
                    .collect(),
                // Status: capabilities list and a received master abort.
                command: 0x2010_0000 | u32::from(command),
                command_writable: 0x0000_0547,
                log: Vec::new(),
                sticky: None,
                written: Vec::new(),
                refuse: None,
            }
        }

        fn writes(&self) -> Vec<(u64, u32)> {
            self.log
                .iter()
                .filter(|(kind, _, _)| *kind == 'w')
                .map(|&(_, at, value)| (at, value))
                .collect()
        }
    }

    impl Config for Fake {
        fn read(&mut self, offset: u64) -> Result<u32, DeviceError> {
            if self.refuse == Some(('r', offset)) {
                return Err(DeviceError::Register(offset));
            }
            let value = match offset {
                COMMAND_AT => self.command,
                _ => self.registers.get(&offset).map_or(0, |r| r.value),
            };
            self.log.push(('r', offset, value));
            Ok(value)
        }

        fn write(&mut self, offset: u64, value: u32) -> Result<(), DeviceError> {
            if self.refuse == Some(('w', offset)) {
                return Err(DeviceError::Register(offset));
            }
            self.log.push(('w', offset, value));
            let first = !self.written.contains(&offset);
            self.written.push(offset);
            if self.sticky == Some(offset) && !first {
                return Ok(());
            }
            if offset == COMMAND_AT {
                let status = (self.command >> 16) & !(value >> 16);
                let command = self.command & !self.command_writable | value & self.command_writable;
                self.command = status << 16 | command & 0xFFFF;
                return Ok(());
            }
            assert_eq!(
                self.command & 3,
                0,
                "an address register written with decoding on"
            );
            if let Some(r) = self.registers.get_mut(&offset) {
                r.value = value & r.writable | r.fixed;
            }
            Ok(())
        }
    }

    #[test]
    fn a_32_bit_register_is_sized_with_decoding_off_and_put_back() {
        let bar = memory_bar(0x1000, 0x8101_1000, 0);
        // The next slot holds a register of its own, not a high half.
        let next = memory_bar(0x1000, 0x8102_0000, 0);
        let mut fake = Fake::new(0x0007, &[(2, bar), (3, next)]);
        let sized = size_bar(&mut fake, 2);
        assert_eq!(
            sized,
            Ok(SizedBar {
                slot: 2,
                bar: Bar::Memory {
                    base: 0x8101_1000,
                    width: Width::Bits32,
                    prefetchable: false
                },
                size: Some(0x1000),
                command: 0x0007,
            })
        );
        // Decoding off (bus mastering kept, the status half written as
        // zeros), all ones, the value back, then the command register.
        assert_eq!(
            fake.writes(),
            [
                (COMMAND_AT, 0x0004),
                (0x18, u32::MAX),
                (0x18, 0x8101_1000),
                (COMMAND_AT, 0x0007),
            ]
        );
        // Left as found, the status bits included.
        assert_eq!(fake.registers[&0x18].value, 0x8101_1000);
        assert_eq!(fake.command, 0x2010_0007);
    }

    #[test]
    fn a_64_bit_register_has_both_halves_sized_and_put_back() {
        // QEMU's NVMe controller: 16 KiB at 0xC0_0000_0000.
        let low = memory_bar(0x4000, 0xC0_0000_0000, 0x4);
        let high = high_half(u32::MAX, 0xC0_0000_0000);
        let mut fake = Fake::new(0x0006, &[(0, low), (1, high)]);
        let sized = size_bar(&mut fake, 0).expect("sized");
        assert_eq!(sized.size, Some(0x4000));
        assert_eq!(
            sized.bar,
            Bar::Memory {
                base: 0xC0_0000_0000,
                width: Width::Bits64,
                prefetchable: false
            }
        );
        assert_eq!(
            fake.writes(),
            [
                (COMMAND_AT, 0x0004),
                (0x10, u32::MAX),
                (0x14, u32::MAX),
                (0x10, 0x0000_0004),
                (0x14, 0xC0),
                (COMMAND_AT, 0x0006),
            ]
        );
        assert_eq!(
            (fake.registers[&0x10].value, fake.registers[&0x14].value),
            (0x4, 0xC0)
        );
        // Both halves read back after all ones, before anything is put
        // back.
        let reads: Vec<u64> = fake
            .log
            .iter()
            .skip_while(|(kind, at, _)| !(*kind == 'w' && *at == 0x14))
            .skip(1)
            .take_while(|(kind, _, _)| *kind == 'r')
            .map(|&(_, at, _)| at)
            .collect();
        assert_eq!(reads, [0x10, 0x14]);
    }

    #[test]
    fn a_prefetchable_register_and_an_io_register_are_sized() {
        let bar = memory_bar(0x10_0000, 0xFE00_0000, 0x8);
        let mut fake = Fake::new(0x0003, &[(0, bar)]);
        let sized = size_bar(&mut fake, 0).expect("sized");
        assert_eq!(sized.size, Some(0x10_0000));
        assert!(matches!(
            sized.bar,
            Bar::Memory {
                prefetchable: true,
                ..
            }
        ));
        // Memory and I/O decoding both off for the sizing, both back on.
        assert_eq!(fake.writes()[0], (COMMAND_AT, 0x0000));
        assert_eq!(fake.command & 0xFFFF, 0x0003);
        // A 32-byte I/O register, its upper bits implemented, and one whose
        // upper 16 bits are hard-wired to zero, as the specification allows
        // for I/O: both 32 bytes.
        for writable in [0xFFFF_FFE0, 0x0000_FFE0] {
            let io = Register {
                writable,
                fixed: 1,
                value: 0x6041,
            };
            let mut fake = Fake::new(0x0001, &[(4, io)]);
            let sized = size_bar(&mut fake, 4).expect("sized");
            assert_eq!(sized.size, Some(32));
            assert_eq!(sized.bar, Bar::Io { base: 0x6040 });
            assert_eq!(fake.registers[&0x20].value, 0x6041);
        }
        // A 4-byte I/O register in the last slot with address bit 2 set:
        // bits 2:1 read `10`, as a 64-bit memory register's do, but bit 0
        // says I/O, so it has no high half and is sized alone.
        let io = Register {
            writable: 0xFFFF_FFFC,
            fixed: 1,
            value: 0xC005,
        };
        let mut fake = Fake::new(0x0001, &[(5, io)]);
        let sized = size_bar(&mut fake, 5).expect("sized");
        assert_eq!((sized.size, sized.bar), (Some(4), Bar::Io { base: 0xC004 }));
        assert_eq!(fake.registers[&0x24].value, 0xC005);
    }

    #[test]
    fn an_unimplemented_register_has_no_size() {
        let mut fake = Fake::new(0x0002, &[]);
        let sized = size_bar(&mut fake, 3).expect("sized");
        assert_eq!(sized.size, None);
        assert_eq!(fake.writes()[1], (0x1C, u32::MAX));
        assert_eq!(fake.command & 0xFFFF, 0x0002);
    }

    #[test]
    fn high_bits_hard_wired_to_zero_are_refused_after_the_register_is_put_back() {
        // A 64-bit register that decodes only 36 address bits: the library
        // reads that as no size ("Base Addresses" makes every upper bit
        // writable).
        let low = memory_bar(0x4000, 0x8_0000_0000, 0x4);
        let high = high_half(0x0000_000F, 0x8_0000_0000);
        let mut fake = Fake::new(0x0006, &[(0, low), (1, high)]);
        assert_eq!(
            size_bar(&mut fake, 0),
            Err(ConfigError::Size {
                error: ReaderError::BadSize,
                low: 0xFFFF_C004,
                high: 0xF,
            })
        );
        assert_eq!(fake.registers[&0x14].value, 0x8);
        assert_eq!(fake.registers[&0x10].value, 0x4);
        assert_eq!(fake.command & 0xFFFF, 0x0006);
        // A reserved width is refused the same way, after the same steps.
        let reserved = Register {
            writable: 0xFFFF_F000,
            fixed: 0x6,
            value: 0x6,
        };
        let mut fake = Fake::new(0x0002, &[(1, reserved)]);
        // A register without a high half is read back as 0 there.
        assert_eq!(
            size_bar(&mut fake, 1),
            Err(ConfigError::Size {
                error: ReaderError::ReservedWidth,
                low: 0xFFFF_F006,
                high: 0,
            })
        );
        assert_eq!(fake.writes().len(), 4);
        assert_eq!(fake.command & 0xFFFF, 0x0002);
    }

    #[test]
    fn a_device_that_does_not_take_its_value_back_is_refused() {
        let low = memory_bar(0x4000, 0xC0_0000_0000, 0x4);
        let high = high_half(u32::MAX, 0xC0_0000_0000);
        for (sticky, offset, wrote, read) in
            [(0x10, 0x10, 0x4, 0xFFFF_C004), (0x14, 0x14, 0xC0, u32::MAX)]
        {
            let mut fake = Fake::new(0x0006, &[(0, low), (1, high)]);
            fake.sticky = Some(sticky);
            assert_eq!(
                size_bar(&mut fake, 0),
                Err(ConfigError::DecodingLeftOff {
                    offset,
                    wrote,
                    read: Some(read)
                })
            );
            // Decoding left off over the all-ones read-back, bus mastering
            // as found.
            assert_eq!(fake.command & 0xFFFF, 0x0004);
            assert_eq!(fake.writes().last(), Some(&(COMMAND_AT, 0x0004)));
        }
        // A command register that does not take its value back: decoding
        // stays off.
        let mut fake = Fake::new(0x0006, &[(0, memory_bar(0x1000, 0x9000_0000, 0))]);
        fake.sticky = Some(COMMAND_AT);
        assert_eq!(
            size_bar(&mut fake, 0),
            Err(ConfigError::NotRestored {
                offset: COMMAND_AT,
                wrote: 0x0006,
                read: 0x0004,
            })
        );
        assert_eq!(fake.registers[&0x10].value, 0x9000_0000);
        // Only I/O decoding, bit 0, not given back is refused too.
        let io = Register {
            writable: 0xFFFF_FFE0,
            fixed: 1,
            value: 0x6041,
        };
        let mut fake = Fake::new(0x0005, &[(4, io)]);
        fake.sticky = Some(COMMAND_AT);
        assert_eq!(
            size_bar(&mut fake, 4),
            Err(ConfigError::NotRestored {
                offset: COMMAND_AT,
                wrote: 0x0005,
                read: 0x0004,
            })
        );
        // One whose decoding does not turn off: the register is not
        // written, and the command register is written back.
        let mut fake = Fake::new(0x0006, &[(0, memory_bar(0x1000, 0x9000_0000, 0))]);
        fake.command_writable = 0x0000_0004;
        assert_eq!(
            size_bar(&mut fake, 0),
            Err(ConfigError::StillDecoding(0x0006))
        );
        assert_eq!(fake.writes(), [(COMMAND_AT, 0x0004), (COMMAND_AT, 0x0006)]);
    }

    #[test]
    fn a_wide_register_in_the_last_slot_and_a_slot_past_the_six_are_refused_unwritten() {
        let low = memory_bar(0x4000, 0xC0_0000_0000, 0x4);
        let mut fake = Fake::new(0x0006, &[(5, low)]);
        assert_eq!(size_bar(&mut fake, 5), Err(ConfigError::WideInLastSlot(5)));
        assert!(fake.writes().is_empty());
        let mut fake = Fake::new(0x0006, &[]);
        assert_eq!(size_bar(&mut fake, 6), Err(ConfigError::NoSlot(6)));
        assert!(fake.log.is_empty());
    }

    #[test]
    fn whatever_fails_once_decoding_is_off_the_registers_are_put_back() {
        let low = memory_bar(0x4000, 0xC0_0000_0000, 0x4);
        let high = high_half(u32::MAX, 0xC0_0000_0000);
        // A refused write leaves the register as found, so decoding comes
        // back on; a refused read leaves it unknown, so decoding stays off.
        for (refuse, error, command) in [
            (
                ('w', 0x10),
                ConfigError::Write(DeviceError::Register(0x10)),
                0x0006,
            ),
            (
                ('w', 0x14),
                ConfigError::Write(DeviceError::Register(0x14)),
                0x0006,
            ),
            (
                ('r', 0x10),
                ConfigError::DecodingLeftOff {
                    offset: 0x10,
                    wrote: 0x4,
                    read: None,
                },
                0x0004,
            ),
            (
                ('r', 0x14),
                ConfigError::DecodingLeftOff {
                    offset: 0x14,
                    wrote: 0xC0,
                    read: None,
                },
                0x0004,
            ),
        ] {
            let mut fake = Fake::new(0x0006, &[(0, low), (1, high)]);
            // Refused only once decoding is off: the reads before are
            // allowed.
            let mut late = LateRefusal {
                fake: &mut fake,
                after: (COMMAND_AT, 0x0004),
                refuse,
                armed: false,
            };
            let result = size_bar(&mut late, 0);
            assert_eq!(result, Err(error), "{refuse:?}");
            assert_eq!(fake.command & 0xFFFF, command, "{refuse:?}");
            assert_eq!(fake.registers[&0x10].value, 0x4, "{refuse:?}");
            assert_eq!(fake.registers[&0x14].value, 0xC0, "{refuse:?}");
        }
        // Refused before decoding is turned off: nothing written.
        for refuse in [
            ('r', COMMAND_AT),
            ('r', 0x10),
            ('r', 0x14),
            ('w', COMMAND_AT),
        ] {
            let mut fake = Fake::new(0x0006, &[(0, low), (1, high)]);
            fake.refuse = Some(refuse);
            assert!(size_bar(&mut fake, 0).is_err());
            assert!(fake.writes().is_empty(), "{refuse:?}");
        }
    }

    /// A fake whose `refuse` starts only once `after` has been written.
    struct LateRefusal<'a> {
        fake: &'a mut Fake,
        after: (u64, u32),
        refuse: (char, u64),
        armed: bool,
    }

    impl Config for LateRefusal<'_> {
        fn read(&mut self, offset: u64) -> Result<u32, DeviceError> {
            if self.armed && self.refuse == ('r', offset) {
                return Err(DeviceError::Register(offset));
            }
            self.fake.read(offset)
        }

        fn write(&mut self, offset: u64, value: u32) -> Result<(), DeviceError> {
            if self.armed && self.refuse == ('w', offset) {
                return Err(DeviceError::Register(offset));
            }
            if (offset, value) == self.after {
                self.armed = true;
            }
            self.fake.write(offset, value)
        }
    }

    #[test]
    fn a_failed_bar_probe_still_checks_the_restored_command() {
        let bar = memory_bar(0x1000, 0x9000_0000, 0);
        for (sticky, command, error) in [
            (None, 6, ConfigError::Write(DeviceError::Register(0x10))),
            (
                Some(COMMAND_AT),
                4,
                ConfigError::NotRestored {
                    offset: COMMAND_AT,
                    wrote: 6,
                    read: 4,
                },
            ),
        ] {
            let mut fake = Fake::new(6, &[(0, bar)]);
            fake.refuse = Some(('w', 0x10));
            fake.sticky = sticky;
            assert_eq!(size_bar(&mut fake, 0), Err(error));
            assert_eq!(fake.command & 0xFFFF, command);
            assert_eq!(fake.log.last(), Some(&('r', COMMAND_AT, fake.command)));
        }

        // The command accepts its old value, but its confirming read fails.
        let mut fake = Fake::new(6, &[(0, bar)]);
        fake.refuse = Some(('w', 0x10));
        let mut late = LateRefusal {
            fake: &mut fake,
            after: (COMMAND_AT, 6),
            refuse: ('r', COMMAND_AT),
            armed: false,
        };
        assert_eq!(
            size_bar(&mut late, 0),
            Err(ConfigError::Read(DeviceError::Register(COMMAND_AT)))
        );
        assert_eq!(fake.command & 0xFFFF, 6);
    }

    #[test]
    fn a_refused_read_of_the_command_register_puts_it_back() {
        let mut fake = Fake::new(0x0006, &[(0, memory_bar(0x1000, 0x9000_0000, 0))]);
        // Refused once decoding is off: the read that checks it.
        let mut late = LateRefusal {
            fake: &mut fake,
            after: (COMMAND_AT, 0x0004),
            refuse: ('r', COMMAND_AT),
            armed: false,
        };
        assert_eq!(
            size_bar(&mut late, 0),
            Err(ConfigError::Read(DeviceError::Register(COMMAND_AT)))
        );
        // The address register untouched, the command register as found.
        assert_eq!(fake.writes(), [(COMMAND_AT, 0x0004), (COMMAND_AT, 0x0006)]);
        assert_eq!(fake.command & 0xFFFF, 0x0006);
    }

    /// A fake that notes every write turning memory or I/O decoding on
    /// while either half of the address register in slot 0 holds something
    /// other than what it held before the sizing, in the order written; and
    /// that refuses every write to `refuse_put` after the first, a device
    /// that refuses its value back.
    struct Watch<'a> {
        fake: &'a mut Fake,
        found: [(u64, u32); 2],
        refuse_put: Option<u64>,
        /// The command value written, the half's offset, what it held.
        over: Vec<(u32, u64, u32)>,
    }

    impl Config for Watch<'_> {
        fn read(&mut self, offset: u64) -> Result<u32, DeviceError> {
            self.fake.read(offset)
        }

        fn write(&mut self, offset: u64, value: u32) -> Result<(), DeviceError> {
            if self.refuse_put == Some(offset) && self.fake.written.contains(&offset) {
                return Err(DeviceError::Register(offset));
            }
            if offset == COMMAND_AT && value & 3 != 0 {
                for (at, was) in self.found {
                    let held = self.fake.registers[&at].value;
                    if held != was {
                        self.over.push((value, at, held));
                    }
                }
            }
            self.fake.write(offset, value)
        }
    }

    #[test]
    fn decoding_never_comes_back_on_over_a_register_not_put_back() {
        let low = memory_bar(0x4000, 0xC0_0000_0000, 0x4);
        let high = high_half(u32::MAX, 0xC0_0000_0000);
        // Put back; a half that does not take its value back; a half whose
        // putting back is refused.
        for (sticky, refuse_put) in [
            (None, None),
            (Some(0x10), None),
            (Some(0x14), None),
            (None, Some(0x10)),
            (None, Some(0x14)),
        ] {
            let mut fake = Fake::new(0x0006, &[(0, low), (1, high)]);
            fake.sticky = sticky;
            let mut watch = Watch {
                fake: &mut fake,
                found: [(0x10, 0x4), (0x14, 0xC0)],
                refuse_put,
                over: Vec::new(),
            };
            let result = size_bar(&mut watch, 0);
            let case = (sticky, refuse_put);
            assert_eq!(watch.over, [], "{case:?}");
            let put_back = sticky.is_none() && refuse_put.is_none();
            assert_eq!(result.is_ok(), put_back, "{case:?}");
            // Decoding back on only over a register put back; bus
            // mastering as found either way.
            let left = if put_back { 0x0006 } else { 0x0004 };
            assert_eq!(fake.command & 0xFFFF, left, "{case:?}");
        }
    }

    #[test]
    fn memory_decoding_is_turned_on_and_nothing_else() {
        let mut fake = Fake::new(0x0000, &[]);
        assert_eq!(enable_memory(&mut fake), Ok(Decoding::TurnedOn));
        assert_eq!(fake.writes(), [(COMMAND_AT, 0x0002)]);
        assert_eq!(fake.command, 0x2010_0002);
        // Bus mastering and I/O decoding as they were.
        let mut fake = Fake::new(0x0405, &[]);
        assert_eq!(enable_memory(&mut fake), Ok(Decoding::TurnedOn));
        assert_eq!(fake.command & 0xFFFF, 0x0407);
        // Already on: nothing written.
        let mut fake = Fake::new(0x0006, &[]);
        assert_eq!(enable_memory(&mut fake), Ok(Decoding::WasOn));
        assert!(fake.writes().is_empty());
        // A bit that does not stick.
        let mut fake = Fake::new(0x0000, &[]);
        fake.command_writable = 0x0000_0004;
        assert_eq!(
            enable_memory(&mut fake),
            Err(ConfigError::DecodingOff(0x0000))
        );
    }

    #[test]
    fn a_register_offset_stays_inside_its_function() {
        let at = Location {
            segment: 0,
            bus: 0,
            device: 5,
            function: 2,
        };
        assert_eq!(offset_in_bus(at, 0x10), Ok((5 * 8 + 2) * 4096 + 0x10));
        assert_eq!(offset_in_bus(at, 0xFFC), Ok((5 * 8 + 2) * 4096 + 0xFFC));
        assert_eq!(offset_in_bus(at, 0xFFD), Err(DeviceError::Register(0xFFD)));
        assert_eq!(
            offset_in_bus(at, 0x1000),
            Err(DeviceError::Register(0x1000))
        );
        assert_eq!(
            offset_in_bus(at, u64::MAX - 1),
            Err(DeviceError::Register(u64::MAX - 1))
        );
        let last = Location {
            device: 31,
            function: 7,
            ..at
        };
        assert_eq!(offset_in_bus(last, 0), Ok(0xFF000));
    }

    fn function(bus: u8, device: u8, vendor: u16, class: u32) -> Function {
        let mut bytes = [0u8; 64];
        bytes[0..2].copy_from_slice(&vendor.to_le_bytes());
        bytes[2..4].copy_from_slice(&0x0010u16.to_le_bytes());
        bytes[9..12].copy_from_slice(&class.to_le_bytes()[..3]);
        Function {
            at: Location {
                segment: 0,
                bus,
                device,
                function: 0,
            },
            bytes,
        }
    }

    #[test]
    fn the_record_keeps_functions_and_buses_up_to_its_bounds() {
        let mut kept: Kept<u32> = Kept::new();
        assert!(kept.buses.last().is_none());
        kept.buses.add(0, 0, 100);
        assert_eq!(kept.buses.last(), Some(&100));
        kept.functions.add(&function(0, 5, 0x1B36, 0x01_08_02));
        let found: Vec<_> = kept.functions().copied().collect();
        assert_eq!(
            found,
            [Found {
                at: Location {
                    segment: 0,
                    bus: 0,
                    device: 5,
                    function: 0
                },
                vendor: 0x1B36,
                device: 0x0010,
                class: Class {
                    class: 1,
                    subclass: 8,
                    interface: 2
                },
            }]
        );
        assert_eq!(kept.bus(found[0].at), Some(&100));
        assert!(not_kept_line(&kept).is_none());
        // An absent function is not kept.
        kept.functions.add(&function(0, 6, 0xFFFF, 0));
        assert_eq!(kept.functions().count(), 1);
        // Up to the bounds, then counted.
        for bus in 1..40u8 {
            kept.buses.add(0, bus, 100 + u32::from(bus));
            assert_eq!(kept.buses.last(), Some(&(100 + u32::from(bus))));
        }
        for device in 0..63u8 {
            kept.functions
                .add(&function(device % 40, device % 32, 0x8086, 0x0C_03_30));
        }
        let retained: Vec<_> = kept.functions().copied().collect();
        assert_eq!(retained.len(), MAX_FUNCTIONS);
        assert_eq!(kept.functions.not_kept, 0);
        for (not_kept, device) in (1..).zip(63..70u8) {
            kept.functions
                .add(&function(device % 40, device % 32, 0x8086, 0x0C_03_30));
            assert_eq!(kept.functions().copied().collect::<Vec<_>>(), retained);
            assert_eq!(kept.functions.not_kept, not_kept);
        }
        assert_eq!((kept.functions.not_kept, kept.buses.not_kept), (7, 8));
        let in_order: Vec<_> = kept.functions().map(|f| f.at.device).take(3).collect();
        assert_eq!(in_order, [5, 0, 1]);
        // A bus past the bound is read while the walk is on it, but not
        // found again.
        let past = Location {
            segment: 0,
            bus: 35,
            device: 0,
            function: 0,
        };
        assert_eq!(kept.bus(past), None);
        assert_eq!(kept.bus(Location { bus: 31, ..past }), Some(&131));
        // Another segment's bus is another bus.
        assert_eq!(
            kept.bus(Location {
                segment: 1,
                bus: 0,
                ..past
            }),
            None
        );
        assert_eq!(
            not_kept_line(&kept).unwrap().as_str(),
            "BISMUTH KERNEL PCI NOT KEPT functions=7 buses=8: the walk keeps the first 64 \
             functions and the first 32 buses' mappings"
        );
        let mut kept: Kept<u32> = Kept::new();
        kept.functions.not_kept = 1;
        assert!(not_kept_line(&kept).is_some());
    }

    #[test]
    fn configuration_access_failures_name_the_operation_and_offset() {
        for (operation, expected) in [
            ('r', "the register may not be read at 0x4"),
            ('w', "the register may not be written at 0x4"),
        ] {
            let mut fake = Fake::new(0x0003, &[]);
            fake.refuse = Some((operation, COMMAND_AT));
            let error = start_bus_mastering(&mut fake).unwrap_err();
            let mut line = Line::new("");
            push_reason(&mut line, &error);
            assert_eq!(line.as_str(), expected);
        }
    }

    #[test]
    fn each_failure_has_its_words() {
        let line = |error: ConfigError| {
            let mut line = Line::new("");
            push_reason(&mut line, &error);
            line.as_str().to_string()
        };
        assert_eq!(
            line(ConfigError::Read(DeviceError::Register(0x1000))),
            "the register may not be read at 0x1000"
        );
        assert_eq!(
            line(ConfigError::Write(DeviceError::Register(0x14))),
            "the register may not be written at 0x14"
        );
        assert_eq!(
            line(ConfigError::Read(DeviceError::Wraps(0x1000))),
            "configuration read failed: the range wraps past the top at 0x1000"
        );
        assert_eq!(
            line(ConfigError::Write(DeviceError::Wraps(0x1000))),
            "configuration write failed: the range wraps past the top at 0x1000"
        );
        assert_eq!(
            line(ConfigError::NoSlot(6)),
            "there is no address register in slot 6"
        );
        assert_eq!(
            line(ConfigError::WideInLastSlot(5)),
            "a 64-bit address register in its last slot, 5"
        );
        assert_eq!(
            line(ConfigError::Size {
                error: ReaderError::BadSize,
                low: 0xFFFF_C004,
                high: 0xF
            }),
            "the address register's read-back is not a size: low=0xffffc004 high=0xf"
        );
        assert_eq!(
            line(ConfigError::Size {
                error: ReaderError::ReservedWidth,
                low: 0xFFFF_F006,
                high: 0
            }),
            "the address register has a reserved width: low=0xfffff006 high=0x0"
        );
        assert_eq!(
            line(ConfigError::NotRestored {
                offset: 0x10,
                wrote: 0x4,
                read: 0xFFFF_C004
            }),
            "the register at 0x10 reads 0xffffc004 after 0x4 was written back"
        );
        assert_eq!(
            line(ConfigError::DecodingLeftOff {
                offset: 0x10,
                wrote: 0x4,
                read: Some(0xFFFF_C004)
            }),
            "the register at 0x10 reads 0xffffc004 after 0x4 was written back, so memory and \
             I/O decoding were left off"
        );
        assert_eq!(
            line(ConfigError::DecodingLeftOff {
                offset: 0x14,
                wrote: 0xC0,
                read: None
            }),
            "the register at 0x14 may not be read back after 0xc0 was written back, so memory \
             and I/O decoding were left off"
        );
        assert_eq!(
            line(ConfigError::StillDecoding(0x6)),
            "decoding did not turn off for the sizing: the command register reads 0x6"
        );
        assert_eq!(
            line(ConfigError::DecodingOff(0x4)),
            "memory decoding did not turn on: the command register reads 0x4"
        );
        assert_eq!(
            line(ConfigError::StillMastering(0x7)),
            "bus mastering did not turn off: the command register reads 0x7"
        );
    }

    #[test]
    fn bus_mastering_is_turned_off_and_nothing_else() {
        // QEMU's controller as the firmware leaves it: I/O and memory
        // decoding and bus mastering on, the status half's bits set.
        let mut fake = Fake::new(0x0007, &[]);
        assert_eq!(
            stop_bus_mastering(&mut fake),
            Ok(Mastering {
                was_on: true,
                command: 0x0003
            })
        );
        // One write, the status half zero so none of its bits is cleared.
        assert_eq!(fake.writes(), [(COMMAND_AT, 0x0003)]);
        assert_eq!(fake.command, 0x2010_0003);
        // Interrupt disable and the rest as they were.
        let mut fake = Fake::new(0x0546, &[]);
        assert_eq!(
            stop_bus_mastering(&mut fake),
            Ok(Mastering {
                was_on: true,
                command: 0x0542
            })
        );
        assert_eq!(fake.writes(), [(COMMAND_AT, 0x0542)]);
        // Already off: nothing written.
        let mut fake = Fake::new(0x0003, &[]);
        assert_eq!(
            stop_bus_mastering(&mut fake),
            Ok(Mastering {
                was_on: false,
                command: 0x0003
            })
        );
        assert!(fake.writes().is_empty());
        // A bit that does not clear.
        let mut fake = Fake::new(0x0007, &[]);
        fake.command_writable = 0x0000_0003;
        assert_eq!(
            stop_bus_mastering(&mut fake),
            Err(ConfigError::StillMastering(0x0007))
        );
        // A refused read or write is the kernel's own fault.
        let mut fake = Fake::new(0x0007, &[]);
        fake.refuse = Some(('w', COMMAND_AT));
        assert_eq!(
            stop_bus_mastering(&mut fake),
            Err(ConfigError::Write(DeviceError::Register(COMMAND_AT)))
        );
        let mut fake = Fake::new(0x0007, &[]);
        fake.refuse = Some(('r', COMMAND_AT));
        assert_eq!(
            stop_bus_mastering(&mut fake),
            Err(ConfigError::Read(DeviceError::Register(COMMAND_AT)))
        );
        assert!(fake.writes().is_empty());
    }

    #[test]
    fn bus_mastering_is_turned_on_with_pin_interrupts_off() {
        // QEMU's controller after the reset: decoding on, bus mastering
        // off. Bits 2 and 10 set in one write, the status half zero.
        let mut fake = Fake::new(0x0003, &[]);
        assert_eq!(start_bus_mastering(&mut fake), Ok(0x0407));
        assert_eq!(fake.writes(), [(COMMAND_AT, 0x0407)]);
        // The status bits were not cleared.
        assert_eq!(fake.command, 0x2010_0407);
        // Every other bit as it was.
        let mut fake = Fake::new(0x0142, &[]);
        assert_eq!(start_bus_mastering(&mut fake), Ok(0x0546));
        assert_eq!(fake.writes(), [(COMMAND_AT, 0x0546)]);
        // Either bit that does not take is refused, with what it reads.
        for (writable, reads) in [(0x0000_0403, 0x0403), (0x0000_0007, 0x0007)] {
            let mut fake = Fake::new(0x0003, &[]);
            fake.command_writable = writable;
            assert_eq!(
                start_bus_mastering(&mut fake),
                Err(ConfigError::NotMastering(reads))
            );
        }
        // A refused access is the kernel's own fault.
        let mut fake = Fake::new(0x0003, &[]);
        fake.refuse = Some(('w', COMMAND_AT));
        assert_eq!(
            start_bus_mastering(&mut fake),
            Err(ConfigError::Write(DeviceError::Register(COMMAND_AT)))
        );
        let mut fake = Fake::new(0x0003, &[]);
        fake.refuse = Some(('r', COMMAND_AT));
        assert_eq!(
            start_bus_mastering(&mut fake),
            Err(ConfigError::Read(DeviceError::Register(COMMAND_AT)))
        );
        assert!(fake.writes().is_empty());
    }

    /// A read-only dword of the fake function.
    fn fixed(value: u32) -> Register {
        Register {
            writable: 0,
            fixed: value,
            value,
        }
    }

    /// QEMU's NVMe controller's header and capabilities as far as
    /// `messages` reads them (the `bismuth-pci` library's capture): vendor
    /// 1B36, MSI-X at 0x40 (control 0x0040, off), PCI Express at 0x80,
    /// power management at 0x60; with `msix` the MSI-X control word given,
    /// and an MSI capability at 0x70 with `msi` its control word if given.
    fn controller_space(msix: u16, msi: Option<u16>) -> Fake {
        let mut fake = Fake::new(0x0003, &[]);
        let next_after_pm = if msi.is_some() { 0x70 } else { 0x80 };
        for (at, value) in [
            (0x00, 0x0010_1B36),
            (0x08, 0x0108_0202),
            (0x34, 0x0000_0040),
            (0x40, u32::from(msix) << 16 | 0x60 << 8 | 0x11),
            (0x44, 0x0000_2000),
            (0x48, 0x0000_3000),
            (0x60, next_after_pm << 8 | 0x01),
            (0x80, 0x0092_0010),
        ] {
            fake.registers.insert(at, fixed(value));
        }
        if let Some(control) = msi {
            fake.registers
                .insert(0x70, fixed(u32::from(control) << 16 | 0x80 << 8 | 0x05));
        }
        fake
    }

    #[test]
    fn the_interrupt_messages_are_read_from_the_capability_list() {
        let mut fake = controller_space(0x0040, None);
        assert_eq!(
            messages(&mut fake),
            Ok(Messages {
                msi: None,
                msix: Some(false)
            })
        );
        assert!(!messages(&mut fake).unwrap().any_on());
        // Every dword of the 256 bytes read, in order, and nothing written.
        let reads: Vec<u64> = fake.log.iter().map(|&(_, at, _)| at).collect();
        assert_eq!(reads[..64], (0..64).map(|i| i * 4).collect::<Vec<_>>()[..]);
        assert!(fake.writes().is_empty());
        // MSI-X on (bit 15), with the function mask too.
        let mut fake = controller_space(0xC040, None);
        let read = messages(&mut fake).unwrap();
        assert_eq!(read.msix, Some(true));
        assert!(read.any_on());
        // MSI present and off, or on (bit 0).
        let mut fake = controller_space(0x0040, Some(0x0080));
        assert_eq!(
            messages(&mut fake),
            Ok(Messages {
                msi: Some(false),
                msix: Some(false)
            })
        );
        let mut fake = controller_space(0x0040, Some(0x0081));
        let read = messages(&mut fake).unwrap();
        assert_eq!(read.msi, Some(true));
        assert!(read.any_on());
        // No capability list at all (status bit 4 clear): neither.
        let mut fake = controller_space(0xC040, None);
        fake.command = 0x0000_0003;
        assert_eq!(
            messages(&mut fake),
            Ok(Messages {
                msi: None,
                msix: None
            })
        );
        // A second capability of each kind counts as well as the first: an
        // MSI-X at 0xB0 after the one at 0x40, and an MSI at 0xC0 after the
        // one at 0x70, each on while the first is off; and each the other
        // way round.
        for (second_msix, second_msi, msix, msi) in [
            (0x8040u16, 0x0080u16, true, false),
            (0x0040, 0x0081, false, true),
            (0x0040, 0x0080, false, false),
        ] {
            let mut fake = controller_space(0x0040, Some(0x0080));
            fake.registers.insert(0x80, fixed(0x0092_0010 | 0xB0 << 8));
            fake.registers
                .insert(0xB0, fixed(u32::from(second_msix) << 16 | 0xC0 << 8 | 0x11));
            fake.registers
                .insert(0xC0, fixed(u32::from(second_msi) << 16 | 0x05));
            let read = messages(&mut fake).unwrap();
            assert_eq!(
                (read.msix, read.msi),
                (Some(msix), Some(msi)),
                "{second_msix:#x} {second_msi:#x}"
            );
            assert_eq!(read.any_on(), msix || msi);
            // The first on and the second off is still on.
            let mut fake = controller_space(0x8040, Some(0x0081));
            fake.registers.insert(0x80, fixed(0x0092_0010 | 0xB0 << 8));
            fake.registers
                .insert(0xB0, fixed(0x0040 << 16 | 0xC0 << 8 | 0x11));
            fake.registers.insert(0xC0, fixed(0x0080 << 16 | 0x05));
            let read = messages(&mut fake).unwrap();
            assert_eq!((read.msix, read.msi), (Some(true), Some(true)));
        }
        // A list that loops is refused.
        let mut fake = controller_space(0x0040, None);
        fake.registers.insert(0x80, fixed(0x0092_4010));
        assert_eq!(
            messages(&mut fake),
            Err(ConfigError::List(ReaderError::CapabilityLoop {
                offset: 0x40
            }))
        );
        // No function there.
        let mut fake = controller_space(0x0040, None);
        fake.registers.insert(0x00, fixed(0xFFFF_FFFF));
        assert_eq!(messages(&mut fake), Err(ConfigError::NoHeader));
        // A refused read.
        let mut fake = controller_space(0x0040, None);
        fake.refuse = Some(('r', 0x44));
        assert_eq!(
            messages(&mut fake),
            Err(ConfigError::Read(DeviceError::Register(0x44)))
        );
    }

    #[test]
    fn the_new_reasons_in_words() {
        for (error, text) in [
            (
                ConfigError::NotMastering(0x0003),
                "bus mastering did not turn on with pin interrupts off: the command register \
                 reads 0x3",
            ),
            (
                ConfigError::NoHeader,
                "its configuration space reads as no function",
            ),
            (
                ConfigError::List(ReaderError::CapabilityLoop { offset: 0x40 }),
                "its capability list is refused at 0x40",
            ),
            (
                ConfigError::List(ReaderError::CapabilityTooShort { offset: 0xFC }),
                "its capability list is refused at 0xfc",
            ),
            (
                ConfigError::List(ReaderError::UnknownLayout),
                "its capability list is refused",
            ),
        ] {
            let mut line = Line::new("");
            push_reason(&mut line, &error);
            assert_eq!(line.as_str(), text);
        }
    }
}
