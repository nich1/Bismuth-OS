//! The walk of the PCI buses, apart from its reads and mappings
//! (`docs/kernel.md`, "The PCI buses"): which buses of each MCFG entry are
//! walked and in what order, which functions are read, what a bridge must
//! say for the buses behind it to be walked, the table frames a bus's
//! mapping must take, and the lines. `kernel/src/ecam.rs` makes the
//! mappings and the reads; the `bismuth-pci` library decodes every byte.
//!
//! Configuration space is reached through the enhanced configuration access
//! mechanism (ECAM): every function of every bus has 4 KiB at a fixed place
//! in a window the MCFG gives (PCI Express Base Specification, "PCI Express
//! Enhanced Configuration Access Mechanism (ECAM)"), so one bus is 32
//! devices of 8 functions, 1 MiB. Only buses that are walked are mapped,
//! one at a time and whole, never the whole window.
//!
//! The walk only reads, and only the 64-byte header of each function: it
//! sizes no address register, enables nothing and writes no register.
//!
//! This file has no hardware code, so `xtask` also compiles it on the
//! development machine (with `#[path]`) and runs the tests at the bottom.

// `xtask` tests the decisions; some items only the kernel uses.
#![cfg_attr(test, allow(dead_code))]

use bismuth_pci::{Bar, Error as ReaderError, Header, Layout, Mcfg, Width};

use crate::acpi::{self, AcpiError, Line};
use crate::space::{self, DeviceError};

/// One bus of configuration space: 32 devices of 8 functions of 4 KiB.
pub const BUS_BYTES: u64 = 1 << 20;
/// The bytes of a function's configuration space the walk reads: the
/// header (PCI Local Bus Specification, "Configuration Space
/// Organization").
pub const HEADER_BYTES: usize = 64;
/// A function's configuration space under ECAM.
const FUNCTION_BYTES: u64 = 4096;

/// Where a function is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Location {
    pub segment: u16,
    pub bus: u8,
    pub device: u8,
    pub function: u8,
}

/// A way the walk fails. Each is a line of its own; the kernel stops after
/// it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PciError {
    /// Looking for the MCFG among the ACPI tables failed.
    Acpi(AcpiError),
    /// The reader refused the MCFG at this address.
    Mcfg { at: u64, error: ReaderError },
    /// The MCFG's entry `index` ends at a bus before the one it starts at.
    EntryBuses { index: u64, start: u8, end: u8 },
    /// The window of the MCFG's entry `index`, from this base, does not fit
    /// in 64 bits.
    EntryWraps { index: u64, base: u64 },
    /// The MCFG's entry `index` shares buses with an earlier entry of the
    /// same segment, so a bus could be walked twice.
    EntryOverlap { index: u64, segment: u16 },
    /// The window of the MCFG's entry `index` may not be mapped, as
    /// `space::plan` says: it overlaps memory the map covers, shares a
    /// 2 MiB block with it, does not fit what is left of the device area,
    /// and so on.
    Window { index: u64, error: DeviceError },
    /// The bus could not be mapped: no free frame for a table, no room
    /// left in the device area, and so on.
    Bus {
        segment: u16,
        bus: u8,
        error: DeviceError,
    },
    /// The bus's mapping took other table frames than planned.
    Frames {
        segment: u16,
        bus: u8,
        planned: u64,
        taken: u64,
    },
    /// A register of the function at `at` could not be read.
    Read { at: Location, error: DeviceError },
    /// The bridge at `at` names buses that are not behind it inside its
    /// entry's buses: `bus < secondary <= subordinate <= end bus` fails.
    BridgeBuses {
        at: Location,
        secondary: u8,
        subordinate: u8,
    },
    /// The bridge at `at` names as its secondary bus one an earlier bridge
    /// already named.
    BusTwice { at: Location, bus: u8 },
    /// The reader refused the address registers of the function at `at`.
    Bars { at: Location, error: ReaderError },
}

/// Where configuration space is read, which the kernel implements with
/// device mappings and the tests over a copy.
pub trait Space {
    /// Whether the `length` bytes from physical address `start` may be
    /// mapped as device memory, as `space::plan` decides, without mapping
    /// anything.
    fn check(&self, start: u64, length: u64) -> Result<(), DeviceError>;
    /// Maps the [`BUS_BYTES`] of one bus from physical address `start` as
    /// device memory, the bus [`Space::read`] reads from then on.
    fn map_bus(&mut self, start: u64) -> Result<Mapped, DeviceError>;
    /// The 32-bit register `offset` bytes into the bus last mapped.
    fn read(&mut self, offset: u64) -> Result<u32, DeviceError>;
}

/// Where a bus was mapped, and what it cost.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mapped {
    /// The address in the device area the bus's first byte went to.
    pub virtual_start: u64,
    /// The table frames the mapping took from the tracker.
    pub frames: u64,
}

/// What the walk found and took.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Walked {
    /// MCFG entries walked.
    pub entries: u64,
    /// Buses mapped and read, each once.
    pub buses: u64,
    /// Functions found.
    pub functions: u64,
    /// Table frames the buses' mappings took.
    pub frames: u64,
}

/// A function found: where it is and its header as read.
pub struct Function {
    pub at: Location,
    pub bytes: [u8; HEADER_BYTES],
}

/// The table frames mapping `length` bytes from `virtual_start` in the
/// device area takes, when everything from the area's start up to
/// `virtual_start` is mapped and nothing past it: one last-level table per
/// 2 MiB, one directory per 1 GiB and one directory-pointer table per
/// 512 GiB that the range touches and the part mapped before does not
/// (Intel SDM vol. 3A ch. 4, "4-Level Paging and 5-Level Paging": a table
/// at each level maps 512 entries of the level below). The device area
/// hands addresses out upward and never twice, so that holds for each
/// mapping in turn.
pub fn table_frames(virtual_start: u64, length: u64) -> u64 {
    let Some(last) = length
        .checked_sub(1)
        .and_then(|less| virtual_start.checked_add(less))
    else {
        return 0;
    };
    [1u64 << 21, 1 << 30, 1 << 39]
        .iter()
        .map(|&span| {
            let touched = last / span - virtual_start / span + 1;
            let shared = virtual_start > space::DEVICE_BASE
                && (virtual_start - 1) / span == virtual_start / span;
            touched - u64::from(shared)
        })
        .sum()
}

/// A set of 256 buses.
struct Buses([u64; 4]);

impl Buses {
    fn has(&self, bus: u8) -> bool {
        let (word, bit) = (usize::from(bus / 64), bus % 64);
        self.0.get(word).is_some_and(|w| w & (1 << bit) != 0)
    }

    fn add(&mut self, bus: u8) {
        let (word, bit) = (usize::from(bus / 64), bus % 64);
        if let Some(w) = self.0.get_mut(word) {
            *w |= 1 << bit;
        }
    }
}

/// Walks every entry of `mcfg`, in table order, through `space`, and gives
/// each function found to `found` as it is read. Per entry: its buses must
/// not end before they start, its window must fit in 64 bits and may be
/// mapped as a whole (so a bad entry is refused before any of it is
/// mapped), and it must share no bus with an earlier entry of its segment.
/// Then its buses are walked from its start bus upward: a bus is mapped and
/// read only if it is the start bus or a bridge found earlier names it as
/// its secondary bus, which must lie above the bridge's own bus, so the
/// walk only moves up, reads each bus at most once and ends after at most
/// 256 buses an entry, whatever the bridges say. Buses between a bridge's
/// secondary and subordinate buses are reached through the bridges on its
/// secondary bus, not walked for themselves.
pub fn walk<S: Space>(
    mcfg: &Mcfg,
    space: &mut S,
    mut found: impl FnMut(&Function),
) -> Result<Walked, PciError> {
    let mut walked = Walked::default();
    for (index, entry) in (0u64..).zip(mcfg.allocations()) {
        if entry.end_bus < entry.start_bus {
            return Err(PciError::EntryBuses {
                index,
                start: entry.start_bus,
                end: entry.end_bus,
            });
        }
        // The window of the entry's own buses: the base is bus 0's even
        // when the entry starts later (PCI Firmware Specification, "MCFG
        // Table Description").
        let wraps = PciError::EntryWraps {
            index,
            base: entry.base,
        };
        let start = entry.address(entry.start_bus, 0, 0).map_err(|_| wraps)?;
        let buses = u64::from(entry.end_bus - entry.start_bus) + 1;
        start.checked_add(buses * BUS_BYTES - 1).ok_or(wraps)?;
        let shared = (0u64..).zip(mcfg.allocations()).any(|(earlier, other)| {
            earlier < index
                && other.segment == entry.segment
                && other.start_bus <= entry.end_bus
                && entry.start_bus <= other.end_bus
        });
        if shared {
            return Err(PciError::EntryOverlap {
                index,
                segment: entry.segment,
            });
        }
        space
            .check(start, buses * BUS_BYTES)
            .map_err(|error| PciError::Window { index, error })?;
        walk_entry(&entry, space, &mut walked, &mut found)?;
        walked.entries += 1;
    }
    Ok(walked)
}

/// Walks the buses of `entry` as [`walk`] says.
fn walk_entry<S: Space>(
    entry: &bismuth_pci::Allocation,
    space: &mut S,
    walked: &mut Walked,
    found: &mut impl FnMut(&Function),
) -> Result<(), PciError> {
    let segment = entry.segment;
    let mut pending = Buses([0; 4]);
    pending.add(entry.start_bus);
    for bus in entry.start_bus..=entry.end_bus {
        if !pending.has(bus) {
            continue;
        }
        let failed = |error| PciError::Bus {
            segment,
            bus,
            error,
        };
        // Inside the entry's buses, and the window was found to fit.
        let start = entry
            .address(bus, 0, 0)
            .map_err(|_| failed(DeviceError::Wraps(entry.base)))?;
        let mapped = space.map_bus(start).map_err(failed)?;
        let planned = table_frames(mapped.virtual_start, BUS_BYTES);
        if mapped.frames != planned {
            return Err(PciError::Frames {
                segment,
                bus,
                planned,
                taken: mapped.frames,
            });
        }
        walked.buses += 1;
        walked.frames += mapped.frames;
        for device in 0..32 {
            let at = Location {
                segment,
                bus,
                device,
                function: 0,
            };
            let Some(first) = read_function(space, at)? else {
                continue;
            };
            // Functions 1 to 7 only when function 0 says the device has
            // them (PCI Local Bus Specification, "Header Type").
            let multi = header(&first).is_some_and(|h| h.multi_function());
            found_function(entry, &first, &mut pending, walked, found)?;
            if !multi {
                continue;
            }
            for function in 1..8 {
                let at = Location { function, ..at };
                if let Some(next) = read_function(space, at)? {
                    found_function(entry, &next, &mut pending, walked, found)?;
                }
            }
        }
    }
    Ok(())
}

/// The header of a function read whole; `None` never happens for one
/// [`read_function`] gave.
fn header(function: &Function) -> Option<Header<'_>> {
    Header::read(&function.bytes).ok().flatten()
}

/// Reads the header of the function at `at` on the bus mapped; `None` if
/// it is absent: the reader takes a vendor ID of 0xFFFF, what a read of an
/// absent function returns, as none (PCI Local Bus Specification, "Device
/// Identification"), so a function that answers all ones is not there.
fn read_function<S: Space>(space: &mut S, at: Location) -> Result<Option<Function>, PciError> {
    let base = (u64::from(at.device) * 8 + u64::from(at.function)) * FUNCTION_BYTES;
    let mut bytes = [0u8; HEADER_BYTES];
    for (offset, chunk) in (0u64..).step_by(4).zip(bytes.chunks_exact_mut(4)) {
        let value = space
            .read(base + offset)
            .map_err(|error| PciError::Read { at, error })?;
        chunk.copy_from_slice(&value.to_le_bytes());
    }
    let function = Function { at, bytes };
    Ok(header(&function).is_some().then_some(function))
}

/// Checks a function found, gives it to `found`, counts it, and if it is a
/// bridge marks its secondary bus to be walked.
fn found_function(
    entry: &bismuth_pci::Allocation,
    function: &Function,
    pending: &mut Buses,
    walked: &mut Walked,
    found: &mut impl FnMut(&Function),
) -> Result<(), PciError> {
    let at = function.at;
    let Some(header) = header(function) else {
        return Ok(());
    };
    // Checked here, so the line has nothing left to refuse; a layout the
    // reader does not know has no registers to print.
    match header.bars() {
        Ok(_) | Err(ReaderError::UnknownLayout) => {}
        Err(error) => return Err(PciError::Bars { at, error }),
    }
    found(function);
    walked.functions += 1;
    // A PCI-to-PCI bridge is header type 1 (PCI-to-PCI Bridge Architecture
    // Specification, "Configuration Space Header"), whatever its class.
    if let Layout::Bridge(bridge) = header.layout() {
        let (secondary, subordinate) = (bridge.secondary_bus, bridge.subordinate_bus);
        if !(at.bus < secondary && secondary <= subordinate && subordinate <= entry.end_bus) {
            return Err(PciError::BridgeBuses {
                at,
                secondary,
                subordinate,
            });
        }
        if pending.has(secondary) {
            return Err(PciError::BusTwice { at, bus: secondary });
        }
        pending.add(secondary);
    }
    Ok(())
}

/// Adds `value` as `digits` lowercase hexadecimal digits, without `0x`.
fn push_digits(line: &mut Line, value: u64, digits: u32) -> &mut Line {
    for shift in (0..digits).rev() {
        let digit = (value >> (shift * 4)) as u8 & 0xF;
        let text = [if digit < 10 {
            b'0' + digit
        } else {
            b'a' + digit - 10
        }];
        line.push(core::str::from_utf8(&text).unwrap_or("?"));
    }
    line
}

/// Adds `0x` and `value` as `digits` hexadecimal digits.
fn push_fixed(line: &mut Line, value: u64, digits: u32) -> &mut Line {
    line.push("0x");
    push_digits(line, value, digits)
}

/// Adds where a function is, `ssss:bb:dd.f`, the usual notation.
fn push_location(line: &mut Line, at: Location) -> &mut Line {
    push_digits(line, at.segment.into(), 4).push(":");
    push_digits(line, at.bus.into(), 2).push(":");
    push_digits(line, at.device.into(), 2).push(".");
    push_digits(line, at.function.into(), 1)
}

/// Adds a bus, `ssss:bb`.
fn push_bus(line: &mut Line, segment: u16, bus: u8) -> &mut Line {
    push_digits(line, segment.into(), 4).push(":");
    push_digits(line, bus.into(), 2)
}

/// `BISMUTH KERNEL PCI ECAM segment=<ssss> base=<address> buses=<bb>-<bb>`:
/// one MCFG entry as the table gives it, before its buses are walked.
pub fn entry_line(entry: &bismuth_pci::Allocation) -> Line {
    let mut line = Line::new("BISMUTH KERNEL PCI ECAM segment=");
    push_digits(&mut line, entry.segment.into(), 4)
        .push(" base=")
        .push_hex(entry.base)
        .push(" buses=");
    push_digits(&mut line, entry.start_bus.into(), 2).push("-");
    push_digits(&mut line, entry.end_bus.into(), 2);
    line
}

/// `BISMUTH KERNEL PCI <ssss:bb:dd.f> vendor=<0xvvvv> device=<0xdddd>
/// class=<0xccsspp> header=<0xhh>`, then for a bridge ` secondary=<bb>
/// subordinate=<bb>`, then ` bar<n>=<kind>:<address>` for each address
/// register that reads as other than zero, as the firmware left it: `io`,
/// `m32` or `m64`, with `p` for a prefetchable memory one, or `mres1` and
/// `mres3` for a memory one of a reserved width, and its address as read.
/// The class is the base class, subclass and programming interface; the
/// header type is the byte as read, the multi-function bit with it.
pub fn function_line(function: &Function) -> Line {
    let mut line = Line::new("BISMUTH KERNEL PCI ");
    push_location(&mut line, function.at);
    let Some(header) = header(function) else {
        line.push(" absent");
        return line;
    };
    let class = header.class();
    line.push(" vendor=");
    push_fixed(&mut line, header.vendor_id().into(), 4).push(" device=");
    push_fixed(&mut line, header.device_id().into(), 4).push(" class=");
    let code = u64::from(class.class) << 16 | u64::from(class.subclass) << 8;
    push_fixed(&mut line, code | u64::from(class.interface), 6).push(" header=");
    let kind = function.bytes.get(0x0E).copied().unwrap_or(0);
    push_fixed(&mut line, kind.into(), 2);
    if let Layout::Bridge(bridge) = header.layout() {
        line.push(" secondary=");
        push_digits(&mut line, bridge.secondary_bus.into(), 2).push(" subordinate=");
        push_digits(&mut line, bridge.subordinate_bus.into(), 2);
    }
    for (slot, bar) in header.bars().into_iter().flatten() {
        line.push(" bar").push_decimal(slot as u64).push("=");
        match bar {
            Bar::Io { base } => line.push("io:").push_hex(base.into()),
            Bar::Memory {
                base,
                width,
                prefetchable,
            } => {
                line.push(match width {
                    Width::Bits32 => "m32",
                    Width::Bits64 => "m64",
                    Width::Reserved(1) => "mres1",
                    Width::Reserved(_) => "mres3",
                });
                line.push(if prefetchable { "p:" } else { ":" })
                    .push_hex(base)
            }
        };
    }
    line
}

/// `BISMUTH KERNEL PCI WALK entries=<n> buses=<n> functions=<n> frames=<n>
/// in-use=<n> stack=<bytes>`: what the walk found and took, the frames the
/// tracker has in use after it, and how deep below the stack's top the
/// search for the MCFG and the walk took the stack.
pub fn walked_line(walked: &Walked, in_use: u64, stack: u64) -> Line {
    let mut line = Line::new("BISMUTH KERNEL PCI WALK entries=");
    line.push_decimal(walked.entries)
        .push(" buses=")
        .push_decimal(walked.buses)
        .push(" functions=")
        .push_decimal(walked.functions)
        .push(" frames=")
        .push_decimal(walked.frames)
        .push(" in-use=")
        .push_decimal(in_use)
        .push(" stack=")
        .push_decimal(stack);
    line
}

/// The line printed when the ACPI tables list no MCFG: no configuration
/// space to walk, which is not an error.
pub const NO_MCFG: &str = "BISMUTH KERNEL PCI NO MCFG";

/// Adds a device error's reason and number as `space` words them.
fn push_device(line: &mut Line, error: DeviceError) {
    let (text, value) = space::device_reason(error);
    line.push(text);
    match value {
        Some(space::Value::Count(count)) => {
            line.push(" ").push_decimal(count);
        }
        Some(space::Value::Address(at)) => {
            line.push(" ").push_hex(at);
        }
        None => {}
    }
}

/// `BISMUTH KERNEL PCI ERROR: ` and what went wrong.
pub fn error_line(error: &PciError) -> Line {
    let mut line = Line::new("BISMUTH KERNEL PCI ERROR: ");
    match *error {
        PciError::Acpi(error) => acpi::push_reason(&mut line, &error),
        PciError::Mcfg { at, error } => match error {
            ReaderError::Table(error) => acpi::push_reason(
                &mut line,
                &AcpiError::Table {
                    name: acpi::Name::Mcfg,
                    at,
                    error,
                },
            ),
            other => {
                line.push("the MCFG at ").push_hex(at).push(match other {
                    ReaderError::BadSignature => " has the wrong signature",
                    ReaderError::Truncated => " is shorter than its reserved bytes",
                    ReaderError::PartialEntry => " is not a whole number of entries",
                    _ => " is refused by the reader",
                });
            }
        },
        PciError::EntryBuses { index, start, end } => {
            line.push("the MCFG's entry ")
                .push_decimal(index)
                .push(" ends before it starts: buses ");
            push_digits(&mut line, start.into(), 2).push("-");
            push_digits(&mut line, end.into(), 2);
        }
        PciError::EntryWraps { index, base } => {
            line.push("the MCFG's entry ")
                .push_decimal(index)
                .push(" has a window past 2^64 from ")
                .push_hex(base);
        }
        PciError::EntryOverlap { index, segment } => {
            line.push("the MCFG's entry ")
                .push_decimal(index)
                .push(" shares buses with an earlier entry of segment ");
            push_digits(&mut line, segment.into(), 4);
        }
        PciError::Window { index, error } => {
            line.push("the MCFG's entry ")
                .push_decimal(index)
                .push(" may not be mapped: ");
            push_device(&mut line, error);
        }
        PciError::Bus {
            segment,
            bus,
            error,
        } => {
            line.push("bus ");
            push_bus(&mut line, segment, bus).push(" may not be mapped: ");
            push_device(&mut line, error);
        }
        PciError::Frames {
            segment,
            bus,
            planned,
            taken,
        } => {
            line.push("bus ");
            push_bus(&mut line, segment, bus)
                .push(" took ")
                .push_decimal(taken)
                .push(" table frames, not the ")
                .push_decimal(planned)
                .push(" planned");
        }
        PciError::Read { at, error } => {
            line.push("the function at ");
            push_location(&mut line, at).push(" may not be read: ");
            push_device(&mut line, error);
        }
        PciError::BridgeBuses {
            at,
            secondary,
            subordinate,
        } => {
            line.push("the bridge at ");
            push_location(&mut line, at).push(" names buses ");
            push_digits(&mut line, secondary.into(), 2).push("-");
            push_digits(&mut line, subordinate.into(), 2)
                .push(" that are not behind it inside its entry");
        }
        PciError::BusTwice { at, bus } => {
            line.push("the bridge at ");
            push_location(&mut line, at).push(" names bus ");
            push_digits(&mut line, bus.into(), 2).push(", which an earlier bridge named");
        }
        PciError::Bars { at, error } => {
            line.push("the function at ");
            push_location(&mut line, at);
            match error {
                ReaderError::WideBarInLastSlot { index } => line
                    .push(" has a 64-bit address register in its last slot, ")
                    .push_decimal(index as u64),
                _ => line.push(" has address registers the reader refuses"),
            };
        }
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    /// Where the device area's first mapping, the local interrupt
    /// controller's page, leaves the next one.
    const AFTER_LAPIC: u64 = space::DEVICE_BASE + 0x1000;
    const BASE: u64 = 0xE000_0000;

    /// Sets the byte at `at` so that `bytes` sum to zero.
    fn fix_checksum(bytes: &mut [u8], at: usize) {
        bytes[at] = 0;
        let sum = bytes.iter().fold(0u8, |sum, b| sum.wrapping_add(*b));
        bytes[at] = sum.wrapping_neg();
    }

    /// An MCFG with these entries (base, segment, start bus, end bus), laid
    /// out as the PCI Firmware Specification's "MCFG Table Description"
    /// gives it: the 36-byte header, 8 reserved bytes, 16 bytes an entry.
    fn mcfg(entries: &[(u64, u16, u8, u8)]) -> Vec<u8> {
        let mut table = vec![0u8; 44];
        table[..4].copy_from_slice(b"MCFG");
        table[8] = 1;
        for &(base, segment, start, end) in entries {
            let mut entry = [0u8; 16];
            entry[..8].copy_from_slice(&base.to_le_bytes());
            entry[8..10].copy_from_slice(&segment.to_le_bytes());
            entry[10] = start;
            entry[11] = end;
            table.extend_from_slice(&entry);
        }
        let length = table.len() as u32;
        table[4..8].copy_from_slice(&length.to_le_bytes());
        fix_checksum(&mut table, 9);
        table
    }

    /// A header type 0 (PCI Local Bus Specification, "Configuration Space
    /// Organization"): IDs at 0 and 2, the class code at 9 to 0x0B, the
    /// header type at 0x0E, the address registers from 0x10.
    fn general(vendor: u16, device: u16, class: u32, multi: bool, bars: [u32; 6]) -> [u8; 64] {
        let mut h = [0u8; 64];
        h[0..2].copy_from_slice(&vendor.to_le_bytes());
        h[2..4].copy_from_slice(&device.to_le_bytes());
        h[9..12].copy_from_slice(&class.to_le_bytes()[..3]);
        h[0x0E] = if multi { 0x80 } else { 0 };
        for (i, bar) in bars.iter().enumerate() {
            h[0x10 + 4 * i..0x14 + 4 * i].copy_from_slice(&bar.to_le_bytes());
        }
        h
    }

    fn device(vendor: u16, device: u16) -> [u8; 64] {
        general(vendor, device, 0x01_08_02, false, [0; 6])
    }

    /// A header type 1, a PCI-to-PCI bridge (PCI-to-PCI Bridge Architecture
    /// Specification): class 06.04, the primary, secondary and subordinate
    /// buses at 0x18 to 0x1A.
    fn bridge(primary: u8, secondary: u8, subordinate: u8) -> [u8; 64] {
        let mut h = general(0x1B36, 0x000C, 0x06_04_00, false, [0; 6]);
        h[0x0E] = 0x01;
        h[0x18] = primary;
        h[0x19] = secondary;
        h[0x1A] = subordinate;
        h
    }

    /// A function's bus, device and function numbers.
    type At = (u8, u8, u8);

    /// Configuration space held as headers by (bus, device, function); every
    /// other function reads as all ones. Counts what the walk maps and reads.
    struct Fake {
        base: u64,
        headers: BTreeMap<At, [u8; 64]>,
        next: u64,
        bus: Option<u8>,
        mapped: Vec<u8>,
        read: Vec<At>,
        check: Result<(), DeviceError>,
        map_fails: Option<(u8, DeviceError)>,
        extra_frames: u64,
        checked: std::cell::RefCell<Vec<(u64, u64)>>,
    }

    impl Fake {
        fn new(base: u64, headers: &[(At, [u8; 64])]) -> Fake {
            Fake {
                base,
                headers: headers.iter().copied().collect(),
                next: AFTER_LAPIC,
                bus: None,
                mapped: Vec::new(),
                read: Vec::new(),
                check: Ok(()),
                map_fails: None,
                extra_frames: 0,
                checked: Default::default(),
            }
        }
    }

    impl Space for Fake {
        fn check(&self, start: u64, length: u64) -> Result<(), DeviceError> {
            self.checked.borrow_mut().push((start, length));
            self.check
        }

        fn map_bus(&mut self, start: u64) -> Result<Mapped, DeviceError> {
            let bus = u8::try_from((start - self.base) / BUS_BYTES).expect("a bus");
            assert_eq!(start % BUS_BYTES, self.base % BUS_BYTES);
            assert!(!self.mapped.contains(&bus), "bus {bus} mapped twice");
            if let Some((at, error)) = self.map_fails
                && at == bus
            {
                return Err(error);
            }
            self.mapped.push(bus);
            self.bus = Some(bus);
            let mapped = Mapped {
                virtual_start: self.next,
                frames: table_frames(self.next, BUS_BYTES) + self.extra_frames,
            };
            self.next += BUS_BYTES;
            Ok(mapped)
        }

        fn read(&mut self, offset: u64) -> Result<u32, DeviceError> {
            assert!(offset.is_multiple_of(4) && offset < BUS_BYTES);
            let bus = self.bus.expect("a bus mapped");
            let (device, function) = ((offset >> 15) as u8, (offset >> 12 & 7) as u8);
            if offset & 0xFFF == 0 {
                self.read.push((bus, device, function));
            }
            let at = (offset & 0xFFF) as usize;
            Ok(match self.headers.get(&(bus, device, function)) {
                Some(h) if at < 64 => u32::from_le_bytes(h[at..at + 4].try_into().unwrap()),
                _ => u32::MAX,
            })
        }
    }

    /// Walks `table` over `fake` and gives the walk's result with the lines.
    fn walk_lines(table: &[u8], fake: &mut Fake) -> (Result<Walked, PciError>, Vec<String>) {
        let mcfg = Mcfg::read(table).expect("an MCFG");
        let mut lines = Vec::new();
        let walked = walk(&mcfg, fake, |f| {
            lines.push(function_line(f).as_str().to_string())
        });
        (walked, lines)
    }

    fn one_entry() -> Vec<u8> {
        mcfg(&[(BASE, 0, 0, 255)])
    }

    #[test]
    fn qemus_bus_0_gives_its_functions() {
        // The configuration data QEMU's q35 machine presents with an NVMe and
        // a USB controller (`pci/tests/data/qemu-q35.md`): the MCFG first,
        // then each function's 256 bytes at its ECAM address.
        let mut rest: &[u8] = include_bytes!("../../pci/tests/data/qemu-q35.bin");
        let mut records = Vec::new();
        while !rest.is_empty() {
            let address = u64::from_le_bytes(rest[..8].try_into().unwrap());
            let length = u32::from_le_bytes(rest[8..12].try_into().unwrap()) as usize;
            records.push((address, rest[12..12 + length].to_vec()));
            rest = &rest[12 + length..];
        }
        let table = records[0].1.clone();
        let mut fake = Fake::new(BASE, &[]);
        for (address, bytes) in &records[1..] {
            let offset = address - BASE;
            let at = (
                (offset >> 20) as u8,
                (offset >> 15 & 31) as u8,
                (offset >> 12 & 7) as u8,
            );
            fake.headers.insert(at, bytes[..64].try_into().unwrap());
        }
        let mcfg = Mcfg::read(&table).expect("QEMU's MCFG");
        let entry = mcfg.allocations().next().expect("one entry");
        assert_eq!(
            entry_line(&entry).as_str(),
            "BISMUTH KERNEL PCI ECAM segment=0000 base=0xe0000000 buses=00-ff"
        );
        let (walked, lines) = walk_lines(&table, &mut fake);
        assert_eq!(
            walked,
            Ok(Walked {
                entries: 1,
                buses: 1,
                functions: 7,
                frames: 0
            })
        );
        assert_eq!(fake.mapped, [0]);
        // What QEMU's monitor listed for this machine (`info pci`): the IDs,
        // classes and address registers, as the firmware left them.
        assert_eq!(
            lines,
            [
                "BISMUTH KERNEL PCI 0000:00:00.0 vendor=0x8086 device=0x29c0 class=0x060000 \
                 header=0x00",
                "BISMUTH KERNEL PCI 0000:00:01.0 vendor=0x1234 device=0x1111 class=0x030000 \
                 header=0x00 bar0=m32p:0x80000000 bar2=m32:0x81011000",
                "BISMUTH KERNEL PCI 0000:00:04.0 vendor=0x1b36 device=0x000d class=0x0c0330 \
                 header=0x00 bar0=m64:0xc000004000",
                "BISMUTH KERNEL PCI 0000:00:05.0 vendor=0x1b36 device=0x0010 class=0x010802 \
                 header=0x00 bar0=m64:0xc000000000",
                "BISMUTH KERNEL PCI 0000:00:1f.0 vendor=0x8086 device=0x2918 class=0x060100 \
                 header=0x80",
                "BISMUTH KERNEL PCI 0000:00:1f.2 vendor=0x8086 device=0x2922 class=0x010601 \
                 header=0x80 bar4=io:0x6040 bar5=m32:0x81010000",
                "BISMUTH KERNEL PCI 0000:00:1f.3 vendor=0x8086 device=0x2930 class=0x0c0500 \
                 header=0x80 bar4=io:0x6000",
            ]
        );
        assert_eq!(
            walked_line(&walked.unwrap(), 9, 12345).as_str(),
            "BISMUTH KERNEL PCI WALK entries=1 buses=1 functions=7 frames=0 in-use=9 stack=12345"
        );
    }

    #[test]
    fn functions_above_0_are_read_only_for_a_multi_function_device() {
        let headers = [
            // Device 1: single-function, but something answers at 1.
            ((0, 1, 0), device(0x1111, 1)),
            ((0, 1, 1), device(0x1111, 2)),
            // Device 2: multi-function, with functions 3 and 7.
            ((0, 2, 0), general(0x2222, 0, 0x0C_03_30, true, [0; 6])),
            ((0, 2, 3), device(0x2222, 3)),
            ((0, 2, 7), device(0x2222, 7)),
            // Device 3: function 0 absent, function 1 there: not a device.
            ((0, 3, 1), device(0x3333, 1)),
        ];
        let mut fake = Fake::new(BASE, &headers);
        let (walked, lines) = walk_lines(&one_entry(), &mut fake);
        assert_eq!(walked.map(|w| w.functions), Ok(4));
        let found: Vec<&str> = lines.iter().map(|l| &l[19..31]).collect();
        assert_eq!(
            found,
            [
                "0000:00:01.0",
                "0000:00:02.0",
                "0000:00:02.3",
                "0000:00:02.7"
            ]
        );
        // Function 0 of all 32 devices, and 1 to 7 of device 2 only.
        assert_eq!(fake.read.len(), 32 + 7);
        assert!(!fake.read.contains(&(0, 1, 1)) && !fake.read.contains(&(0, 3, 1)));
    }

    #[test]
    fn a_function_that_answers_all_ones_is_not_there() {
        let headers = [((0, 0, 0), [0xFF; 64]), ((0, 4, 0), device(0x1234, 5))];
        let mut fake = Fake::new(BASE, &headers);
        let (walked, lines) = walk_lines(&one_entry(), &mut fake);
        assert_eq!(walked.map(|w| (w.buses, w.functions)), Ok((1, 1)));
        assert!(lines[0].starts_with("BISMUTH KERNEL PCI 0000:00:04.0 vendor=0x1234"));
        // An empty bus, all of it all ones, is walked and finds nothing.
        let mut fake = Fake::new(BASE, &[]);
        let (walked, lines) = walk_lines(&one_entry(), &mut fake);
        assert_eq!(walked.map(|w| (w.buses, w.functions)), Ok((1, 0)));
        assert!(lines.is_empty());
    }

    #[test]
    fn the_walk_follows_bridges_and_nested_bridges_only() {
        let headers = [
            // A bridge to buses 1 to 3, a bridge on 1 to 2 to 3, one on 2 to
            // 3, a device on 3; a bridge to the empty bus 4; a device on bus
            // 6, which no bridge names, so it is never walked.
            ((0, 1, 0), bridge(0, 1, 3)),
            ((1, 0, 0), bridge(1, 2, 3)),
            ((2, 0, 0), bridge(2, 3, 3)),
            ((3, 0, 0), device(0xAAAA, 3)),
            ((0, 2, 0), bridge(0, 4, 4)),
            ((6, 0, 0), device(0xBBBB, 6)),
        ];
        let mut fake = Fake::new(BASE, &headers);
        let (walked, lines) = walk_lines(&one_entry(), &mut fake);
        assert_eq!(fake.mapped, [0, 1, 2, 3, 4]);
        assert_eq!(walked.map(|w| (w.buses, w.functions)), Ok((5, 5)));
        assert!(lines.iter().all(|l| !l.contains("0xbbbb")));
        assert_eq!(
            lines[0],
            "BISMUTH KERNEL PCI 0000:00:01.0 vendor=0x1b36 device=0x000c class=0x060400 \
             header=0x01 secondary=01 subordinate=03"
        );
        assert!(lines[4].starts_with("BISMUTH KERNEL PCI 0000:03:00.0 vendor=0xaaaa"));
    }

    #[test]
    fn a_bridge_must_lead_up_inside_its_entry() {
        let at = |bus, device| Location {
            segment: 0,
            bus,
            device,
            function: 0,
        };
        for (header, secondary, subordinate) in [
            // A loop: back to its own bus, or to one before it.
            (bridge(1, 1, 1), 1, 1),
            (bridge(1, 0, 3), 0, 3),
            // Secondary past subordinate, and past the entry's last bus.
            (bridge(1, 3, 2), 3, 2),
            (bridge(1, 2, 0x20), 2, 0x20),
        ] {
            let headers = [((0, 0, 0), bridge(0, 1, 0x10)), ((1, 0, 0), header)];
            let mut fake = Fake::new(BASE, &headers);
            let table = mcfg(&[(BASE, 0, 0, 0x1F)]);
            assert_eq!(
                walk_lines(&table, &mut fake).0,
                Err(PciError::BridgeBuses {
                    at: at(1, 0),
                    secondary,
                    subordinate
                })
            );
        }
        // Two bridges naming the same bus.
        let headers = [((0, 0, 0), bridge(0, 1, 1)), ((0, 5, 0), bridge(0, 1, 1))];
        let mut fake = Fake::new(BASE, &headers);
        assert_eq!(
            walk_lines(&one_entry(), &mut fake).0,
            Err(PciError::BusTwice {
                at: at(0, 5),
                bus: 1
            })
        );
    }

    #[test]
    fn an_entry_starting_late_is_walked_from_its_own_first_bus() {
        // The base is bus 0's, so bus 0x40's space is 0x40 MiB above it.
        let headers = [((0x40, 0, 0), device(0x1234, 0)), ((0, 0, 0), device(9, 9))];
        let mut fake = Fake::new(BASE, &headers);
        let (walked, lines) = walk_lines(&mcfg(&[(BASE, 3, 0x40, 0x7F)]), &mut fake);
        assert_eq!(fake.mapped, [0x40]);
        // The window checked is the entry's 64 buses, from bus 0x40's MiB.
        assert_eq!(
            *fake.checked.borrow(),
            [(BASE + 0x40 * BUS_BYTES, 0x40 * BUS_BYTES)]
        );
        assert_eq!(walked.map(|w| w.functions), Ok(1));
        assert!(lines[0].starts_with("BISMUTH KERNEL PCI 0003:40:00.0 "));
        // Two entries, two segments with the same buses: both walked.
        let mut fake = Fake::new(BASE, &[]);
        let table = mcfg(&[(BASE, 0, 0, 0x0F), (BASE, 1, 0, 0x0F)]);
        let mcfg = Mcfg::read(&table).unwrap();
        // The fake holds one segment's space; a second entry maps bus 0
        // again, so give it a space of its own.
        let mut two = TwoSegments(&mut fake, Fake::new(BASE, &[]));
        let walked = walk(&mcfg, &mut two, |_| {});
        assert_eq!(walked.map(|w| (w.entries, w.buses)), Ok((2, 2)));
    }

    /// The fake's space for the first segment, then another for the next.
    struct TwoSegments<'a>(&'a mut Fake, Fake);

    impl Space for TwoSegments<'_> {
        fn check(&self, start: u64, length: u64) -> Result<(), DeviceError> {
            self.0.check(start, length)
        }
        fn map_bus(&mut self, start: u64) -> Result<Mapped, DeviceError> {
            if self.0.mapped.is_empty() {
                self.0.map_bus(start)
            } else {
                self.1.next = self.0.next;
                self.1.map_bus(start)
            }
        }
        fn read(&mut self, offset: u64) -> Result<u32, DeviceError> {
            if self.1.mapped.is_empty() {
                self.0.read(offset)
            } else {
                self.1.read(offset)
            }
        }
    }

    #[test]
    fn a_bad_entry_is_refused_before_any_of_it_is_mapped() {
        for (entries, error) in [
            (
                vec![(BASE, 0, 5, 3)],
                PciError::EntryBuses {
                    index: 0,
                    start: 5,
                    end: 3,
                },
            ),
            // Half a bus below the top; a bus's start past it; three buses
            // where two fit.
            (
                vec![(u64::MAX - 0x7FFFF, 0, 0, 0)],
                PciError::EntryWraps {
                    index: 0,
                    base: u64::MAX - 0x7FFFF,
                },
            ),
            (
                vec![(u64::MAX - 0xFFFFF, 0, 0x10, 0x10)],
                PciError::EntryWraps {
                    index: 0,
                    base: u64::MAX - 0xFFFFF,
                },
            ),
            (
                vec![(u64::MAX - 0x1F_FFFF, 0, 0, 2)],
                PciError::EntryWraps {
                    index: 0,
                    base: u64::MAX - 0x1F_FFFF,
                },
            ),
            (
                vec![(BASE, 0, 0, 0x10), (BASE + (1 << 28), 0, 0x10, 0x20)],
                PciError::EntryOverlap {
                    index: 1,
                    segment: 0,
                },
            ),
        ] {
            let mut fake = Fake::new(BASE, &[]);
            let (walked, _) = walk_lines(&mcfg(&entries), &mut fake);
            assert_eq!(walked, Err(error), "{entries:x?}");
            // Only the first of two entries may have been walked.
            assert!(fake.mapped.len() <= 1);
        }
        // The window's check refuses: memory the map covers, no room.
        for refusal in [DeviceError::Covered(BASE), DeviceError::NoRoom(65536)] {
            let mut fake = Fake::new(BASE, &[((0, 0, 0), device(1, 1))]);
            fake.check = Err(refusal);
            let (walked, _) = walk_lines(&one_entry(), &mut fake);
            assert_eq!(
                walked,
                Err(PciError::Window {
                    index: 0,
                    error: refusal
                })
            );
            assert!(fake.mapped.is_empty());
        }
    }

    #[test]
    fn a_failed_mapping_or_unplanned_frames_stop_the_walk() {
        let headers = [((0, 0, 0), bridge(0, 1, 1)), ((1, 0, 0), device(1, 1))];
        for error in [DeviceError::NoFrame, DeviceError::NoRoom(256)] {
            let mut fake = Fake::new(BASE, &headers);
            fake.map_fails = Some((1, error));
            assert_eq!(
                walk_lines(&one_entry(), &mut fake).0,
                Err(PciError::Bus {
                    segment: 0,
                    bus: 1,
                    error
                })
            );
        }
        let mut fake = Fake::new(BASE, &headers);
        fake.extra_frames = 1;
        assert_eq!(
            walk_lines(&one_entry(), &mut fake).0,
            Err(PciError::Frames {
                segment: 0,
                bus: 0,
                planned: 0,
                taken: 1
            })
        );
    }

    #[test]
    fn registers_the_reader_refuses_stop_the_walk() {
        // A 64-bit memory register in slot 5, with no slot for its high half.
        let bad = general(1, 1, 0, false, [0, 0, 0, 0, 0, 0x0000_0004]);
        let mut fake = Fake::new(BASE, &[((0, 7, 0), bad)]);
        assert_eq!(
            walk_lines(&one_entry(), &mut fake).0,
            Err(PciError::Bars {
                at: Location {
                    segment: 0,
                    bus: 0,
                    device: 7,
                    function: 0
                },
                error: ReaderError::WideBarInLastSlot { index: 5 }
            })
        );
        // A header type the reader does not know has no registers to print,
        // which is no error.
        let mut cardbus = device(1, 1);
        cardbus[0x0E] = 0x02;
        let mut fake = Fake::new(BASE, &[((0, 0, 0), cardbus)]);
        let (walked, lines) = walk_lines(&one_entry(), &mut fake);
        assert_eq!(walked.map(|w| w.functions), Ok(1));
        assert!(lines[0].ends_with(" header=0x02"));
    }

    /// Tables for the paging library in a map, frames counted as handed out.
    struct Counted {
        tables: BTreeMap<u64, Box<[u64; 512]>>,
        next: u64,
    }

    impl bismuth_paging::PhysicalMemory for Counted {
        fn allocate_frame(&mut self) -> Option<u64> {
            self.next += 4096;
            Some(self.next)
        }

        fn table(&mut self, address: u64) -> &mut [u64; 512] {
            self.tables
                .entry(address)
                .or_insert_with(|| Box::new([0; 512]))
        }
    }

    #[test]
    fn the_planned_frames_are_what_the_table_builder_takes() {
        let mut memory = Counted {
            tables: BTreeMap::new(),
            next: 0x10_0000,
        };
        let root = memory.allocate();
        // The local interrupt controller's page first, then buses, a whole
        // 256-bus window and more buses past it.
        let mut at = space::DEVICE_BASE;
        let mut lengths = vec![4096];
        lengths.extend([BUS_BYTES; 5]);
        lengths.push(256 * BUS_BYTES);
        lengths.extend([BUS_BYTES; 3]);
        let mut taken = Vec::new();
        for length in lengths {
            let before = memory.next;
            bismuth_paging::map_with_caching(
                &mut memory,
                root,
                at,
                0xE000_0000,
                length,
                space::DEVICE_PERMISSIONS,
                bismuth_paging::Caching::Uncached,
            )
            .expect("mapped");
            let frames = (memory.next - before) / 4096;
            assert_eq!(table_frames(at, length), frames, "{at:#x} {length:#x}");
            taken.push(frames);
            at += length;
        }
        // The controller's page takes a directory-pointer table, a directory
        // and a last-level table; bus 0 fits in that last-level table, every
        // second bus after needs one more; the whole window 128.
        assert_eq!(taken, [3, 0, 1, 0, 1, 0, 128, 1, 0, 1]);
        assert_eq!(table_frames(AFTER_LAPIC, 0), 0);
    }

    impl Counted {
        fn allocate(&mut self) -> u64 {
            bismuth_paging::PhysicalMemory::allocate_frame(self).unwrap()
        }
    }

    #[test]
    fn every_kind_of_address_register_has_its_text() {
        let f = Function {
            at: Location {
                segment: 0xFFFF,
                bus: 0xFF,
                device: 31,
                function: 7,
            },
            bytes: general(
                0xABCD,
                0x0102,
                0xFF_FF_FF,
                true,
                [
                    0x0000_C001,
                    0xFEBD_1008,
                    0x0000_000C,
                    0x0000_8000,
                    0x0010_0002,
                    0x0010_0006,
                ],
            ),
        };
        assert_eq!(
            function_line(&f).as_str(),
            "BISMUTH KERNEL PCI ffff:ff:1f.7 vendor=0xabcd device=0x0102 class=0xffffff \
             header=0x80 bar0=io:0xc000 bar1=m32p:0xfebd1000 bar2=m64p:0x800000000000 \
             bar4=mres1:0x100000 bar5=mres3:0x100000"
        );
        // The longest a function's line can be: six 32-bit prefetchable
        // registers at the top of the low 4 GiB.
        let longest = Function {
            bytes: general(0xFFFF - 1, 0xFFFF, 0xFF_FF_FF, true, [0xFFFF_FFF8; 6]),
            ..f
        };
        let text = function_line(&longest);
        assert_eq!(text.as_str().len(), 212);
        assert!(text.as_str().ends_with(" bar5=m32p:0xfffffff0"));
        assert!(text.as_str().len() < Line::CAPACITY);
        // A bridge's buses after its header type.
        let b = Function {
            bytes: bridge(0, 0x10, 0x1F),
            ..f
        };
        assert!(
            function_line(&b)
                .as_str()
                .ends_with(" header=0x01 secondary=10 subordinate=1f")
        );
    }

    #[test]
    fn each_error_has_a_line_of_its_own() {
        let at = Location {
            segment: 0,
            bus: 2,
            device: 3,
            function: 4,
        };
        let cases = [
            (
                PciError::Acpi(AcpiError::Refused {
                    name: acpi::Name::Mcfg,
                    at: 0xF776000,
                    refusal: acpi::Refusal::NotAcpi,
                }),
                "the MCFG at 0xf776000 is not in ACPI memory",
            ),
            (
                PciError::Mcfg {
                    at: 0xF776000,
                    error: ReaderError::Table(bismuth_acpi::Error::BadChecksum),
                },
                "the MCFG at 0xf776000 fails its checksum",
            ),
            (
                PciError::Mcfg {
                    at: 0xF776000,
                    error: ReaderError::Truncated,
                },
                "the MCFG at 0xf776000 is shorter than its reserved bytes",
            ),
            (
                PciError::Mcfg {
                    at: 0xF776000,
                    error: ReaderError::PartialEntry,
                },
                "the MCFG at 0xf776000 is not a whole number of entries",
            ),
            (
                PciError::EntryBuses {
                    index: 1,
                    start: 5,
                    end: 3,
                },
                "the MCFG's entry 1 ends before it starts: buses 05-03",
            ),
            (
                PciError::EntryWraps {
                    index: 0,
                    base: 0xFFFF_FFFF_FFF0_0000,
                },
                "the MCFG's entry 0 has a window past 2^64 from 0xfffffffffff00000",
            ),
            (
                PciError::EntryOverlap {
                    index: 2,
                    segment: 1,
                },
                "the MCFG's entry 2 shares buses with an earlier entry of segment 0001",
            ),
            (
                PciError::Window {
                    index: 0,
                    error: DeviceError::Covered(0xE000_0000),
                },
                "the MCFG's entry 0 may not be mapped: the range overlaps memory the map \
                 covers at 0xe0000000",
            ),
            (
                PciError::Window {
                    index: 0,
                    error: DeviceError::InMap(0xE000_0000),
                },
                "the MCFG's entry 0 may not be mapped: the range shares a 2 MiB block the map \
                 maps at 0xe0000000",
            ),
            (
                PciError::Bus {
                    segment: 0,
                    bus: 1,
                    error: DeviceError::NoFrame,
                },
                "bus 0000:01 may not be mapped: no free frame for a table",
            ),
            (
                PciError::Bus {
                    segment: 0,
                    bus: 1,
                    error: DeviceError::NoRoom(256),
                },
                "bus 0000:01 may not be mapped: the range does not fit what is left of the \
                 device area, pages: 256",
            ),
            (
                PciError::Frames {
                    segment: 0,
                    bus: 1,
                    planned: 1,
                    taken: 2,
                },
                "bus 0000:01 took 2 table frames, not the 1 planned",
            ),
            (
                PciError::Read {
                    at,
                    error: DeviceError::Register(0x100000),
                },
                "the function at 0000:02:03.4 may not be read: the register may not be read at \
                 0x100000",
            ),
            (
                PciError::BridgeBuses {
                    at,
                    secondary: 1,
                    subordinate: 1,
                },
                "the bridge at 0000:02:03.4 names buses 01-01 that are not behind it inside \
                 its entry",
            ),
            (
                PciError::BusTwice { at, bus: 3 },
                "the bridge at 0000:02:03.4 names bus 03, which an earlier bridge named",
            ),
            (
                PciError::Bars {
                    at,
                    error: ReaderError::WideBarInLastSlot { index: 5 },
                },
                "the function at 0000:02:03.4 has a 64-bit address register in its last slot, 5",
            ),
        ];
        for (error, text) in cases {
            assert_eq!(
                error_line(&error).as_str(),
                format!("BISMUTH KERNEL PCI ERROR: {text}")
            );
        }
    }

    #[test]
    fn a_damaged_mcfg_reads_as_the_readers_error() {
        let mut table = one_entry();
        table[20] ^= 1;
        let error = Mcfg::read(&table).map(|_| ()).unwrap_err();
        assert_eq!(
            error_line(&PciError::Mcfg { at: 0x1000, error }).as_str(),
            "BISMUTH KERNEL PCI ERROR: the MCFG at 0x1000 fails its checksum"
        );
    }
}
