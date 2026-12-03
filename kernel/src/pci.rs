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

/// A way the walk fails: none is about one function, which is skipped
/// instead ([`Skip`]). Each is a line of its own; the kernel stops after
/// it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PciError {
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
    /// A register of the function at `at` could not be read: the mapping
    /// refused the offset, which the walk computes itself, so this is the
    /// kernel's fault, not the function's.
    Read { at: Location, error: DeviceError },
}

/// Why the walk does not follow a function it found. The function is
/// printed with what could be read of it, nothing behind it is walked, and
/// the walk carries on: one odd function on real hardware is no reason to
/// stop the kernel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Skip {
    /// A bridge whose secondary and subordinate buses are both 0: the
    /// firmware left it unconfigured.
    Unconfigured,
    /// A bridge whose buses are not behind it inside its entry: `bus <
    /// secondary <= subordinate <= end bus` fails.
    NotBehind,
    /// A bridge whose subordinate bus lies past `limit`, the last bus the
    /// bridge that leads to its own bus reaches (its entry's last bus for a
    /// root bus).
    OutsideParent { limit: u8 },
    /// A bridge naming as its secondary bus one an earlier bridge named.
    BusTwice,
    /// A bridge whose inclusive bus range overlaps an accepted sibling.
    SiblingOverlap,
    /// The reader refused the function's address registers.
    Bars(ReaderError),
}

/// What the walk gives its caller as it reads, in order.
pub enum Event<'a> {
    /// A function found and checked: its line has nothing left to refuse.
    Function(&'a Function),
    /// A function found that the walk does not follow, and why.
    Skipped(&'a Function, Skip),
    /// A host bridge (class 06, subclass 00) on an entry's first bus after
    /// the first one there, given after its own line: another host bridge
    /// may root buses no bridge on the first bus leads to, which the walk
    /// does not reach. Finding those needs the firmware's ACPI namespace,
    /// which the kernel cannot read yet.
    Host { at: Location },
}

/// Where configuration space is read, which the kernel implements with
/// device mappings and the tests over a copy.
pub trait Space {
    /// Whether the `length` bytes from physical address `start` may be
    /// mapped as device memory, as `space::plan` decides, without mapping
    /// anything.
    fn check(&self, start: u64, length: u64) -> Result<(), DeviceError>;
    /// Maps the [`BUS_BYTES`] of bus `bus` of `segment`, from physical
    /// address `start`, as device memory, the bus [`Space::read`] reads from
    /// then on.
    fn map_bus(&mut self, segment: u16, bus: u8, start: u64) -> Result<Mapped, DeviceError>;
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
    /// Functions found and followed.
    pub functions: u64,
    /// Functions found and not followed ([`Skip`]).
    pub skipped: u64,
    /// Host bridges after the first on an entry's first bus
    /// ([`Event::Host`]).
    pub hosts: u64,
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

/// The buses of one entry the walk has reached, and for each the last bus
/// a bridge on it may name.
struct Reached {
    /// A set of 256 buses.
    buses: [u64; 4],
    /// For a bus a bridge led to, that bridge's subordinate bus; for the
    /// entry's first bus, the entry's last bus.
    limits: [u8; 256],
    /// Whether a host bridge was found on the entry's first bus.
    host: bool,
}

impl Reached {
    fn has(&self, bus: u8) -> bool {
        let (word, bit) = (usize::from(bus / 64), bus % 64);
        self.buses.get(word).is_some_and(|w| w & (1 << bit) != 0)
    }

    fn add(&mut self, bus: u8, limit: u8) {
        let (word, bit) = (usize::from(bus / 64), bus % 64);
        if let Some(w) = self.buses.get_mut(word) {
            *w |= 1 << bit;
        }
        if let Some(l) = self.limits.get_mut(usize::from(bus)) {
            *l = limit;
        }
    }

    fn limit(&self, bus: u8) -> u8 {
        self.limits.get(usize::from(bus)).copied().unwrap_or(0)
    }
}

/// Walks every entry of `mcfg`, in table order, through `space`, and gives
/// what it finds to `found` as it reads it. Per entry: its buses must not
/// end before they start, its window must fit in 64 bits and may be mapped
/// as a whole (so a bad entry is refused before any of it is mapped), and
/// it must share no bus with an earlier entry of its segment. Then its
/// buses are walked from its first bus upward: a bus is mapped and read
/// only if it is the first or a bridge found earlier names it as its
/// secondary bus, which must lie above the bridge's own bus and inside the
/// buses of the bridge that leads to its own, so the walk only moves up,
/// reads each bus at most once and ends after at most 256 buses an entry,
/// whatever the bridges say. Buses between a bridge's secondary and
/// subordinate buses are reached through the bridges on its secondary bus,
/// not walked for themselves.
///
/// A function the walk will not follow ([`Skip`]) is given as
/// [`Event::Skipped`], nothing behind it is walked, and the walk carries
/// on. A bus that is the root of another host bridge is not reached: a
/// host bridge after the first on the entry's first bus is given as
/// [`Event::Host`].
pub fn walk<S: Space>(
    mcfg: &Mcfg,
    space: &mut S,
    mut found: impl FnMut(Event<'_>),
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
        // Every configuration register the walk reads is a dword at a
        // multiple of four from the start of the window.
        if !start.is_multiple_of(4) {
            return Err(PciError::Window {
                index,
                error: DeviceError::Unaligned(start),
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
    found: &mut impl FnMut(Event<'_>),
) -> Result<(), PciError> {
    let segment = entry.segment;
    let mut reached = Reached {
        buses: [0; 4],
        limits: [0; 256],
        host: false,
    };
    reached.add(entry.start_bus, entry.end_bus);
    for bus in entry.start_bus..=entry.end_bus {
        if !reached.has(bus) {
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
        let mapped = space.map_bus(segment, bus, start).map_err(failed)?;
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
        // Reservations belong to this parent bus, across all its functions.
        let mut siblings = [0u64; 4];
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
            found_function(entry, &first, &mut reached, &mut siblings, walked, found);
            if !multi {
                continue;
            }
            for function in 1..8 {
                let at = Location { function, ..at };
                if let Some(next) = read_function(space, at)? {
                    found_function(entry, &next, &mut reached, &mut siblings, walked, found);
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
/// it is absent: a vendor ID of 0xFFFF, what a read of an absent function
/// returns (PCI Local Bus Specification, "Device Identification"), so a
/// function that answers all ones is not there. The first register, which
/// holds the vendor ID, is read first, and the other fifteen only if it
/// says something is there.
fn read_function<S: Space>(space: &mut S, at: Location) -> Result<Option<Function>, PciError> {
    let base = (u64::from(at.device) * 8 + u64::from(at.function)) * FUNCTION_BYTES;
    let mut bytes = [0u8; HEADER_BYTES];
    for (offset, chunk) in (0u64..).step_by(4).zip(bytes.chunks_exact_mut(4)) {
        let value = space
            .read(base + offset)
            .map_err(|error| PciError::Read { at, error })?;
        if offset == 0 && value & 0xFFFF == 0xFFFF {
            return Ok(None);
        }
        chunk.copy_from_slice(&value.to_le_bytes());
    }
    let function = Function { at, bytes };
    Ok(header(&function).is_some().then_some(function))
}

/// Checks a function found, gives it to `found` as found or skipped and
/// counts it, and if it is a bridge to be followed marks its secondary bus
/// to be walked; then, if it is a host bridge on the entry's first bus
/// after the first there, gives [`Event::Host`].
fn found_function(
    entry: &bismuth_pci::Allocation,
    function: &Function,
    reached: &mut Reached,
    siblings: &mut [u64; 4],
    walked: &mut Walked,
    found: &mut impl FnMut(Event<'_>),
) {
    let Some(header) = header(function) else {
        return;
    };
    match follow(entry, function.at, &header, reached, siblings) {
        Some(skip) => {
            found(Event::Skipped(function, skip));
            walked.skipped += 1;
        }
        None => {
            found(Event::Function(function));
            walked.functions += 1;
        }
    }
    // A host bridge is base class 06, subclass 00 (PCI Local Bus
    // Specification, appendix D, "Class Codes").
    let class = header.class();
    if function.at.bus == entry.start_bus && (class.class, class.subclass) == (0x06, 0x00) {
        if reached.host {
            found(Event::Host { at: function.at });
            walked.hosts += 1;
        }
        reached.host = true;
    }
}

/// Why the function at `at` with `header` is not followed, or `None`, and
/// then, if it is a bridge, its secondary bus marked as reached, with its
/// subordinate bus as the limit of the bridges on it.
fn follow(
    entry: &bismuth_pci::Allocation,
    at: Location,
    header: &Header<'_>,
    reached: &mut Reached,
    siblings: &mut [u64; 4],
) -> Option<Skip> {
    // Checked here, so the line has nothing left to refuse; a layout the
    // reader does not know has no registers to print.
    match header.bars() {
        Ok(_) | Err(ReaderError::UnknownLayout) => {}
        Err(error) => return Some(Skip::Bars(error)),
    }
    // A PCI-to-PCI bridge is header type 1 (PCI-to-PCI Bridge Architecture
    // Specification, "Configuration Space Header"), whatever its class.
    let Layout::Bridge(bridge) = header.layout() else {
        return None;
    };
    let (secondary, subordinate) = (bridge.secondary_bus, bridge.subordinate_bus);
    if secondary == 0 && subordinate == 0 {
        return Some(Skip::Unconfigured);
    }
    if !(at.bus < secondary && secondary <= subordinate && subordinate <= entry.end_bus) {
        return Some(Skip::NotBehind);
    }
    let limit = reached.limit(at.bus);
    if subordinate > limit {
        return Some(Skip::OutsideParent { limit });
    }
    if reached.has(secondary) {
        return Some(Skip::BusTwice);
    }
    // Secondary through subordinate is inclusive (Intel Core i7 LGA2011
    // Datasheet Volume 2, 3.2.4.13-14). Keeping the first accepted sibling
    // is our traversal policy; it does not change hardware routing.
    if (secondary..=subordinate).any(|bus| siblings[usize::from(bus / 64)] & (1 << (bus % 64)) != 0)
    {
        return Some(Skip::SiblingOverlap);
    }
    for bus in secondary..=subordinate {
        siblings[usize::from(bus / 64)] |= 1 << (bus % 64);
    }
    reached.add(secondary, subordinate);
    None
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
pub fn push_location(line: &mut Line, at: Location) -> &mut Line {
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
        push_bar(&mut line, bar);
    }
    line
}

/// Adds an address register as the function lines give it: `io`, `m32` or
/// `m64`, with `p` for a prefetchable memory one, or `mres1` and `mres3`
/// for a memory one of a reserved width, then `:` and its address.
pub fn push_bar(line: &mut Line, bar: Bar) {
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

/// A function's line ([`function_line`]) and ` skipped: ` with why the
/// walk does not follow it. A function whose address registers the reader
/// refused has none listed.
pub fn skipped_line(function: &Function, skip: Skip) -> Line {
    let mut line = function_line(function);
    line.push(" skipped: ");
    match skip {
        Skip::Unconfigured => line.push("the bridge's buses are not set up"),
        Skip::NotBehind => line.push("the bridge's buses are not behind it inside its entry"),
        Skip::OutsideParent { limit } => {
            line.push("the bridge's buses reach past its parent's last, ");
            push_digits(&mut line, limit.into(), 2)
        }
        Skip::BusTwice => line.push("an earlier bridge named its secondary bus"),
        Skip::SiblingOverlap => line.push("the bridge's buses overlap an earlier sibling's"),
        Skip::Bars(ReaderError::WideBarInLastSlot { index }) => line
            .push("a 64-bit address register in its last slot, ")
            .push_decimal(index as u64),
        Skip::Bars(_) => line.push("address registers the reader refuses"),
    };
    line
}

/// `BISMUTH KERNEL PCI HOST <ssss:bb:dd.f> is another host bridge; any
/// buses it roots are not walked` ([`Event::Host`]). Some machines have
/// several such functions that root nothing, so the line does not claim
/// there are such buses.
pub fn host_line(at: Location) -> Line {
    let mut line = Line::new("BISMUTH KERNEL PCI HOST ");
    push_location(&mut line, at).push(" is another host bridge; any buses it roots are not walked");
    line
}

/// The line for what the walk gave.
pub fn event_line(event: &Event<'_>) -> Line {
    match *event {
        Event::Function(function) => function_line(function),
        Event::Skipped(function, skip) => skipped_line(function, skip),
        Event::Host { at } => host_line(at),
    }
}

/// `BISMUTH KERNEL PCI WALK entries=<n> buses=<n> functions=<n>
/// skipped=<n> hosts=<n> frames=<n> in-use=<n> stack=<bytes>`: what the
/// walk found and took ([`Walked`]), the frames the tracker has in use
/// after it, and how deep below the stack's top the walk took the stack.
pub fn walked_line(walked: &Walked, in_use: u64, stack: u64) -> Line {
    let mut line = Line::new("BISMUTH KERNEL PCI WALK entries=");
    line.push_decimal(walked.entries)
        .push(" buses=")
        .push_decimal(walked.buses)
        .push(" functions=")
        .push_decimal(walked.functions)
        .push(" skipped=")
        .push_decimal(walked.skipped)
        .push(" hosts=")
        .push_decimal(walked.hosts)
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
pub fn push_device(line: &mut Line, error: DeviceError) {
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

/// The line printed when the ACPI tables list MCFGs and the reading refused
/// every one, the last for `error` (`acpi::Optional::Refused`):
/// `BISMUTH KERNEL PCI NO MCFG: ` and why, as the ACPI lines word it. The
/// kernel does without the buses, as with none listed.
pub fn no_mcfg_line(error: &AcpiError) -> Line {
    let mut line = Line::new(NO_MCFG);
    line.push(": ");
    acpi::push_reason(&mut line, error);
    line
}

/// `BISMUTH KERNEL PCI ERROR: ` and what went wrong.
pub fn error_line(error: &PciError) -> Line {
    let mut line = Line::new("BISMUTH KERNEL PCI ERROR: ");
    match *error {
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
        /// The segment named with each bus mapped.
        segments: Vec<u16>,
        /// The functions whose first register was read.
        read: Vec<At>,
        /// Every register read: its bus and its offset in the bus.
        reads: Vec<(u8, u64)>,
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
                segments: Vec::new(),
                read: Vec::new(),
                reads: Vec::new(),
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

        fn map_bus(&mut self, segment: u16, at: u8, start: u64) -> Result<Mapped, DeviceError> {
            let bus = u8::try_from((start - self.base) / BUS_BYTES).expect("a bus");
            assert_eq!(at, bus, "the bus named is the one mapped");
            self.segments.push(segment);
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
            self.reads.push((bus, offset));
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
        let walked = walk(&mcfg, fake, |event| {
            lines.push(event_line(&event).as_str().to_string())
        });
        (walked, lines)
    }

    /// The registers read on `bus`.
    fn reads_on(fake: &Fake, bus: u8) -> usize {
        fake.reads.iter().filter(|(b, _)| *b == bus).count()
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
                skipped: 0,
                hosts: 0,
                frames: 0
            })
        );
        assert_eq!(fake.mapped, [0]);
        // The first register of function 0 of the 32 devices and of
        // functions 1 to 7 of the multi-function device 0x1f, and the other
        // fifteen of each of the seven functions found: 144 reads, where
        // sixteen for each function read would be 624.
        assert_eq!(reads_on(&fake, 0), 32 + 7 + 7 * 15);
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
            "BISMUTH KERNEL PCI WALK entries=1 buses=1 functions=7 skipped=0 hosts=0 frames=0 \
             in-use=9 stack=12345"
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
        // Function 0 of all 32 devices, and 1 to 7 of device 2 only; the
        // first register of each, and the other fifteen of the four found.
        assert_eq!(fake.read.len(), 32 + 7);
        assert!(!fake.read.contains(&(0, 1, 1)) && !fake.read.contains(&(0, 3, 1)));
        assert_eq!(reads_on(&fake, 0), 32 + 7 + 4 * 15);
    }

    #[test]
    fn a_function_that_answers_all_ones_is_not_there() {
        let headers = [((0, 0, 0), [0xFF; 64]), ((0, 4, 0), device(0x1234, 5))];
        let mut fake = Fake::new(BASE, &headers);
        let (walked, lines) = walk_lines(&one_entry(), &mut fake);
        assert_eq!(walked.map(|w| (w.buses, w.functions)), Ok((1, 1)));
        assert!(lines[0].starts_with("BISMUTH KERNEL PCI 0000:00:04.0 vendor=0x1234"));
        // An all-ones vendor ID ends the function's reads at its first.
        assert_eq!(reads_on(&fake, 0), 32 + 15);
        // A vendor ID of all ones with other bits not all ones is still
        // nothing there.
        let mut half = [0u8; 64];
        half[..2].copy_from_slice(&[0xFF, 0xFF]);
        let mut fake = Fake::new(BASE, &[((0, 0, 0), half)]);
        let (walked, lines) = walk_lines(&one_entry(), &mut fake);
        assert_eq!(walked.map(|w| (w.buses, w.functions)), Ok((1, 0)));
        assert!(lines.is_empty());
        assert_eq!(reads_on(&fake, 0), 32);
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

    /// A host bridge, class 06.00, as QEMU's q35 machine has at 00:00.0 and
    /// its `pxb-pcie` device presents on bus 0 for the root bus it adds.
    fn host(device: u16) -> [u8; 64] {
        general(0x1B36, device, 0x06_00_00, false, [0; 6])
    }

    #[test]
    fn another_host_bridge_on_the_first_bus_has_a_line_saying_its_buses_are_not_walked() {
        let headers = [
            ((0, 0, 0), host(0x29C0)),
            ((0, 3, 0), device(0x3333, 3)),
            // A second host bridge rooting bus 0x80, a root port there to
            // 0x81 and a device behind it: none of those buses is reached.
            ((0, 9, 0), host(0x000B)),
            ((0x80, 0, 0), bridge(0x80, 0x81, 0x81)),
            ((0x81, 0, 0), device(0xCCCC, 0x81)),
            // A bridge to bus 1, with a host bridge behind it: only the first
            // bus's host bridges are counted.
            ((0, 0x1F, 0), bridge(0, 1, 1)),
            ((1, 0, 0), host(0x1111)),
        ];
        let mut fake = Fake::new(BASE, &headers);
        let (walked, lines) = walk_lines(&one_entry(), &mut fake);
        assert_eq!(fake.mapped, [0, 1]);
        assert_eq!(
            walked.map(|w| (w.functions, w.skipped, w.hosts)),
            Ok((5, 0, 1))
        );
        assert_eq!(
            lines[2..4],
            [
                "BISMUTH KERNEL PCI 0000:00:09.0 vendor=0x1b36 device=0x000b class=0x060000 \
                 header=0x00",
                "BISMUTH KERNEL PCI HOST 0000:00:09.0 is another host bridge; any buses it \
                 roots are not walked",
            ]
        );
        assert_eq!(lines.len(), 6);
        assert!(
            lines
                .iter()
                .all(|l| !l.contains(" 0000:80:") && !l.contains(" 0000:81:"))
        );
        // The first host bridge on a later entry's first bus is that entry's
        // first: no line.
        let mut fake = Fake::new(BASE, &[((0x40, 0, 0), host(1)), ((0x40, 1, 0), host(2))]);
        let (walked, lines) = walk_lines(&mcfg(&[(BASE, 0, 0x40, 0x4F)]), &mut fake);
        assert_eq!(walked.map(|w| w.hosts), Ok(1));
        assert!(lines[2].starts_with("BISMUTH KERNEL PCI HOST 0000:40:01.0 "));
    }

    /// A walk of the one entry of buses 0 to 0x1F over `headers`, with a
    /// bridge on bus 0 to buses 1 to 0x10 and a device after it, and a
    /// device on bus 1 after whatever `headers` puts there.
    fn walk_behind_a_bridge(
        headers: &[(At, [u8; 64])],
    ) -> (Fake, Result<Walked, PciError>, Vec<String>) {
        let mut all = vec![
            ((0, 0, 0), bridge(0, 1, 0x10)),
            ((0, 5, 0), device(0x5555, 5)),
            ((1, 9, 0), device(0x9999, 9)),
        ];
        all.extend_from_slice(headers);
        let mut fake = Fake::new(BASE, &all);
        let (walked, lines) = walk_lines(&mcfg(&[(BASE, 0, 0, 0x1F)]), &mut fake);
        (fake, walked, lines)
    }

    #[test]
    fn an_odd_bridge_is_skipped_with_its_line_and_the_walk_carries_on() {
        let start = "BISMUTH KERNEL PCI 0000:01:00.0 vendor=0x1b36 device=0x000c class=0x060400 \
                     header=0x01";
        for (header, line) in [
            // Left unconfigured by the firmware.
            (
                bridge(0, 0, 0),
                "secondary=00 subordinate=00 skipped: the bridge's buses are not set up",
            ),
            // A loop: back to its own bus, or to one before it.
            (
                bridge(1, 1, 1),
                "secondary=01 subordinate=01 skipped: the bridge's buses are not behind it \
                 inside its entry",
            ),
            (
                bridge(1, 0, 3),
                "secondary=00 subordinate=03 skipped: the bridge's buses are not behind it \
                 inside its entry",
            ),
            // Secondary past subordinate, and past the entry's last bus.
            (
                bridge(1, 3, 2),
                "secondary=03 subordinate=02 skipped: the bridge's buses are not behind it \
                 inside its entry",
            ),
            (
                bridge(1, 2, 0x20),
                "secondary=02 subordinate=20 skipped: the bridge's buses are not behind it \
                 inside its entry",
            ),
            // Inside the entry, but past the last bus of the bridge to bus 1,
            // in part or whole.
            (
                bridge(1, 2, 0x11),
                "secondary=02 subordinate=11 skipped: the bridge's buses reach past its \
                 parent's last, 10",
            ),
            (
                bridge(1, 0x11, 0x12),
                "secondary=11 subordinate=12 skipped: the bridge's buses reach past its \
                 parent's last, 10",
            ),
        ] {
            // Something answers on every bus the odd bridge could name, but
            // nothing behind it is walked; the walk carries on past it on
            // bus 1 and on bus 0.
            let mut headers = vec![((1, 0, 0), header)];
            headers.extend((2..=0x1F).map(|bus| ((bus, 0, 0), device(0xEEEE, bus.into()))));
            let (fake, walked, lines) = walk_behind_a_bridge(&headers);
            assert_eq!(
                walked.map(|w| (w.buses, w.functions, w.skipped)),
                Ok((2, 3, 1)),
                "{line}"
            );
            assert_eq!(fake.mapped, [0, 1], "{line}");
            assert_eq!(lines.len(), 4, "{line}");
            assert!(lines[1].starts_with("BISMUTH KERNEL PCI 0000:00:05.0 vendor=0x5555"));
            assert_eq!(lines[2], format!("{start} {line}"));
            assert!(lines[3].starts_with("BISMUTH KERNEL PCI 0000:01:09.0 vendor=0x9999"));
        }
    }

    #[test]
    fn a_bridge_inside_its_parents_buses_is_followed() {
        // The bridge to bus 1 reaches 0x10; one on bus 1 to 2 to 0x10, the
        // whole of it, is followed.
        let (fake, walked, lines) = walk_behind_a_bridge(&[
            ((1, 0, 0), bridge(1, 2, 0x10)),
            ((2, 0, 0), device(0x2222, 2)),
        ]);
        assert_eq!(walked.map(|w| (w.functions, w.skipped)), Ok((5, 0)));
        assert_eq!(fake.mapped, [0, 1, 2]);
        assert!(lines[4].starts_with("BISMUTH KERNEL PCI 0000:02:00.0 vendor=0x2222"));
    }

    #[test]
    fn sibling_ranges_keep_the_first_and_allow_only_disjoint_later_bridges() {
        // Partial overlap, containment, shared endpoints, adjacency, and
        // every bitmap word boundary including the final bus.
        for (a, b, overlaps) in [
            ((2, 5), (4, 7), true),
            ((2, 8), (4, 6), true),
            ((2, 4), (4, 6), true),
            ((2, 4), (5, 7), false),
            ((63, 64), (64, 65), true),
            ((127, 128), (128, 129), true),
            ((191, 192), (192, 193), true),
            ((253, 255), (255, 255), true),
            ((254, 254), (255, 255), false),
        ] {
            for (first, second) in [(a, b), (b, a)] {
                for multi in [false, true] {
                    let mut first_header = bridge(0, first.0, first.1);
                    if multi {
                        first_header[0x0E] |= 0x80;
                    }
                    let later = if multi { (0, 0, 7) } else { (0, 31, 0) };
                    let headers = [
                        ((0, 0, 0), first_header),
                        (later, bridge(0, second.0, second.1)),
                        ((first.0, 0, 0), device(0xAAAA, 1)),
                        ((second.0, 0, 0), device(0xBBBB, 2)),
                    ];
                    let mut fake = Fake::new(BASE, &headers);
                    let (walked, lines) = walk_lines(&one_entry(), &mut fake);
                    let mut expected = vec![0, first.0];
                    if !overlaps {
                        expected.push(second.0);
                    }
                    expected.sort();
                    assert_eq!(fake.mapped, expected, "{first:?} {second:?} multi={multi}");
                    assert_eq!(walked.map(|w| w.skipped), Ok(u64::from(overlaps)));
                    assert_eq!(
                        lines[1]
                            .ends_with(" skipped: the bridge's buses overlap an earlier sibling's"),
                        overlaps
                    );
                }
            }
        }
    }

    #[test]
    fn sibling_reservations_are_local_and_rejected_ranges_reserve_nothing() {
        let headers = [
            ((0, 0, 0), bridge(0, 1, 10)),
            // These are siblings inside the accepted parent. The rejected
            // 4..8 must neither map 4 nor reserve 7..8 against the next.
            ((1, 0, 0), bridge(1, 2, 6)),
            ((1, 1, 0), bridge(1, 4, 8)),
            ((1, 2, 0), bridge(1, 7, 8)),
            // Rejected before the overlap check: outside the parent.
            ((1, 3, 0), bridge(1, 9, 11)),
            ((1, 4, 0), bridge(1, 9, 10)),
            // Children reuse their parent's reserved buses.
            ((7, 0, 0), bridge(7, 8, 8)),
            ((2, 0, 0), bridge(2, 3, 6)),
        ];
        let mut fake = Fake::new(BASE, &headers);
        let (walked, lines) = walk_lines(&one_entry(), &mut fake);
        assert_eq!(fake.mapped, [0, 1, 2, 3, 7, 8, 9]);
        assert_eq!(walked.map(|w| (w.functions, w.skipped)), Ok((6, 2)));
        assert!(lines[2].ends_with(" skipped: the bridge's buses overlap an earlier sibling's"));
        assert!(
            lines[4].ends_with(" skipped: the bridge's buses reach past its parent's last, 0a")
        );
    }

    #[test]
    fn duplicate_secondary_and_bad_registers_reserve_no_extra_buses() {
        let mut bad = bridge(0, 9, 12);
        // A 64-bit address register in the bridge's last slot is refused.
        bad[0x14] = 4;
        let headers = [
            ((0, 0, 0), bridge(0, 2, 4)),
            ((0, 1, 0), bridge(0, 2, 8)),
            ((0, 2, 0), bridge(0, 5, 8)),
            ((0, 3, 0), bad),
            ((0, 4, 0), bridge(0, 9, 12)),
        ];
        let mut fake = Fake::new(BASE, &headers);
        let (walked, lines) = walk_lines(&one_entry(), &mut fake);
        assert_eq!(fake.mapped, [0, 2, 5, 9]);
        assert_eq!(walked.map(|w| (w.functions, w.skipped)), Ok((3, 2)));
        assert!(lines[1].ends_with(" skipped: an earlier bridge named its secondary bus"));
        assert!(lines[3].ends_with(" skipped: a 64-bit address register in its last slot, 1"));
    }

    #[test]
    fn a_bus_two_bridges_name_is_walked_through_the_first_only() {
        let headers = [
            ((0, 0, 0), bridge(0, 1, 1)),
            ((0, 5, 0), bridge(0, 1, 1)),
            ((0, 6, 0), device(0x6666, 6)),
            ((1, 0, 0), device(0x1111, 1)),
        ];
        let mut fake = Fake::new(BASE, &headers);
        let (walked, lines) = walk_lines(&one_entry(), &mut fake);
        assert_eq!(walked.map(|w| (w.functions, w.skipped)), Ok((3, 1)));
        assert_eq!(
            lines[1],
            "BISMUTH KERNEL PCI 0000:00:05.0 vendor=0x1b36 device=0x000c class=0x060400 \
             header=0x01 secondary=01 subordinate=01 skipped: an earlier bridge named its \
             secondary bus"
        );
        assert!(lines[2].starts_with("BISMUTH KERNEL PCI 0000:00:06.0 vendor=0x6666"));
        // Bus 1 walked once.
        assert_eq!(fake.mapped, [0, 1]);
        assert_eq!(
            lines
                .iter()
                .filter(|l| l.contains(" 0000:01:00.0 "))
                .count(),
            1
        );
    }

    #[test]
    fn registers_the_reader_refuses_skip_the_function() {
        // A 64-bit memory register in slot 5, with no slot for its high half,
        // on function 0 of a multi-function device whose function 1 is there.
        let bad = general(1, 1, 0, true, [0, 0, 0, 0, 0, 0x0000_0004]);
        // A bridge whose 64-bit register is in its last slot, 1.
        let mut bad_bridge = bridge(0, 1, 1);
        bad_bridge[0x14] = 0x04;
        let headers = [
            ((0, 7, 0), bad),
            ((0, 7, 1), device(1, 2)),
            ((0, 8, 0), bad_bridge),
            ((1, 0, 0), device(0x1111, 1)),
        ];
        let mut fake = Fake::new(BASE, &headers);
        let (walked, lines) = walk_lines(&one_entry(), &mut fake);
        assert_eq!(walked.map(|w| (w.functions, w.skipped)), Ok((1, 2)));
        assert_eq!(
            lines,
            [
                "BISMUTH KERNEL PCI 0000:00:07.0 vendor=0x0001 device=0x0001 class=0x000000 \
                 header=0x80 skipped: a 64-bit address register in its last slot, 5",
                "BISMUTH KERNEL PCI 0000:00:07.1 vendor=0x0001 device=0x0002 class=0x010802 \
                 header=0x00",
                "BISMUTH KERNEL PCI 0000:00:08.0 vendor=0x1b36 device=0x000c class=0x060400 \
                 header=0x01 secondary=01 subordinate=01 skipped: a 64-bit address register in \
                 its last slot, 1",
            ]
        );
        // Not walked behind the bridge.
        assert_eq!(fake.mapped, [0]);
        // A header type the reader does not know has no registers to print,
        // which is no reason to skip it.
        let mut cardbus = device(1, 1);
        cardbus[0x0E] = 0x02;
        let mut fake = Fake::new(BASE, &[((0, 0, 0), cardbus)]);
        let (walked, lines) = walk_lines(&one_entry(), &mut fake);
        assert_eq!(walked.map(|w| (w.functions, w.skipped)), Ok((1, 0)));
        assert!(lines[0].ends_with(" header=0x02"));
    }

    #[test]
    fn an_entry_starting_late_is_walked_from_its_own_first_bus() {
        // The base is bus 0's, so bus 0x40's space is 0x40 MiB above it.
        let headers = [((0x40, 0, 0), device(0x1234, 0)), ((0, 0, 0), device(9, 9))];
        let mut fake = Fake::new(BASE, &headers);
        let (walked, lines) = walk_lines(&mcfg(&[(BASE, 3, 0x40, 0x7F)]), &mut fake);
        assert_eq!(fake.mapped, [0x40]);
        assert_eq!(fake.segments, [3]);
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
        assert_eq!(
            (two.0.segments.as_slice(), two.1.segments.as_slice()),
            (&[0][..], &[1][..])
        );
    }

    /// The fake's space for the first segment, then another for the next.
    struct TwoSegments<'a>(&'a mut Fake, Fake);

    impl Space for TwoSegments<'_> {
        fn check(&self, start: u64, length: u64) -> Result<(), DeviceError> {
            self.0.check(start, length)
        }
        fn map_bus(&mut self, segment: u16, bus: u8, start: u64) -> Result<Mapped, DeviceError> {
            if self.0.mapped.is_empty() {
                self.0.map_bus(segment, bus, start)
            } else {
                self.1.next = self.0.next;
                self.1.map_bus(segment, bus, start)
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
    fn an_ecam_window_must_allow_dword_reads_before_mapping() {
        for remainder in 1..=3 {
            let base = BASE + remainder;
            let mut fake = Fake::new(base, &[]);
            let (walked, _) = walk_lines(&mcfg(&[(base, 7, 1, 2)]), &mut fake);
            assert!(fake.mapped.is_empty(), "mapped buses: {:?}", fake.mapped);
            assert_eq!(
                walked,
                Err(PciError::Window {
                    index: 0,
                    error: DeviceError::Unaligned(base + BUS_BYTES),
                })
            );
        }
        for base in [BASE, BASE + 4] {
            let mut fake = Fake::new(base, &[]);
            let (walked, _) = walk_lines(&mcfg(&[(base, 7, 1, 2)]), &mut fake);
            assert_eq!(walked.map(|result| result.buses), Ok(1));
            assert_eq!(fake.mapped, [1]);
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
            // Two entries of one segment sharing one bus, 0x10: the later
            // one starting at the bus the earlier ends at, or ending at the
            // bus the earlier starts at.
            (
                vec![(BASE, 0, 0, 0x10), (BASE, 0, 0x10, 0x20)],
                PciError::EntryOverlap {
                    index: 1,
                    segment: 0,
                },
            ),
            (
                vec![(BASE, 0, 0x10, 0x20), (BASE, 0, 0, 0x10)],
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
        // Two entries of one segment that meet without sharing a bus, in
        // either order: both walked.
        for entries in [
            [(BASE, 0, 0, 0x0F), (BASE, 0, 0x10, 0x1F)],
            [(BASE, 0, 0x10, 0x1F), (BASE, 0, 0, 0x0F)],
        ] {
            let mut fake = Fake::new(BASE, &[]);
            let (walked, _) = walk_lines(&mcfg(&entries), &mut fake);
            assert_eq!(walked.map(|w| (w.entries, w.buses)), Ok((2, 2)));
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
    fn the_longest_line_the_walk_makes_fits() {
        let at = Location {
            segment: 0xFFFF,
            bus: 0xFF,
            device: 31,
            function: 7,
        };
        // Each register in its longest form: all of its address digits set
        // and the longest kind of its own, `io`, `m32p`, `mres1p`, `mres3p`,
        // or the low half of an `m64p`, whose high half is the next slot's
        // value; or zero, not listed.
        let kinds = [
            0,
            0xFFFF_FFFD,
            0xFFFF_FFF8,
            0xFFFF_FFFA,
            0xFFFF_FFFE,
            0xFFFF_FFFC,
        ];
        let mut longest = 0;
        let mut longest_line = String::new();
        let mut keep = |line: Line| {
            assert!(line.as_str().len() < Line::CAPACITY, "{}", line.as_str());
            if line.as_str().len() > longest {
                longest = line.as_str().len();
                longest_line = line.as_str().to_string();
            }
        };
        // Every choice for the six registers of a header type 0, and the two
        // of a bridge, with each reason a function is skipped.
        for choice in 0..kinds.len().pow(6) {
            let mut bars = [0u32; 6];
            for (slot, bar) in bars.iter_mut().enumerate() {
                *bar = kinds[choice / kinds.len().pow(slot as u32) % kinds.len()];
            }
            let function = Function {
                at,
                bytes: general(0xFFFF - 1, 0xFFFF, 0xFF_FF_FF, true, bars),
            };
            // A header type 0 is only ever skipped for its registers, and
            // then has none listed.
            let refused = |function: &Function| header(function).unwrap().bars().err();
            keep(function_line(&function));
            if let Some(error) = refused(&function) {
                keep(skipped_line(&function, Skip::Bars(error)));
            }
            if choice < kinds.len().pow(2) {
                let mut bytes = bridge(0xFF, 0xFF, 0xFF);
                bytes[0..4].copy_from_slice(&[0xFE, 0xFF, 0xFF, 0xFF]);
                bytes[0x0E] = 0x81;
                bytes[0x10..0x14].copy_from_slice(&bars[0].to_le_bytes());
                bytes[0x14..0x18].copy_from_slice(&bars[1].to_le_bytes());
                let function = Function { at, bytes };
                keep(function_line(&function));
                let skips = match refused(&function) {
                    Some(error) => vec![Skip::Bars(error), Skip::Bars(ReaderError::BadSize)],
                    None => vec![
                        Skip::Unconfigured,
                        Skip::NotBehind,
                        Skip::OutsideParent { limit: 0xFF },
                        Skip::BusTwice,
                        Skip::SiblingOverlap,
                    ],
                };
                for skip in skips {
                    keep(skipped_line(&function, skip));
                }
            }
        }
        keep(host_line(at));
        // The walk's line with every count at twelve digits, far past any
        // machine's, and the deepest stack figure a 64 KiB stack allows.
        let many = 999_999_999_999;
        let walked = Walked {
            entries: many,
            buses: many,
            functions: many,
            skipped: many,
            hosts: many,
            frames: many,
        };
        keep(walked_line(&walked, many, 65536));
        // Six prefetchable memory registers of a reserved width, each 23
        // bytes, after the 86 every function's line starts with.
        assert_eq!(longest, 224, "{longest_line}");
        assert!(longest_line.contains(" bar0=mres") && longest_line.ends_with("p:0xfffffff0"));
    }

    #[test]
    fn each_error_has_a_line_of_its_own() {
        let at = Location {
            segment: 0,
            bus: 2,
            device: 3,
            function: 4,
        };
        for (error, text) in [
            (
                ReaderError::Table(bismuth_acpi::Error::BadChecksum),
                "the MCFG at 0xf776000 fails its checksum",
            ),
            (
                ReaderError::Truncated,
                "the MCFG at 0xf776000 is shorter than its reserved bytes",
            ),
            (
                ReaderError::PartialEntry,
                "the MCFG at 0xf776000 is not a whole number of entries",
            ),
            (
                ReaderError::BadSignature,
                "the MCFG at 0xf776000 has the wrong signature",
            ),
        ] {
            assert_eq!(
                no_mcfg_line(&AcpiError::Mcfg {
                    at: 0xF776000,
                    error
                })
                .as_str(),
                format!("BISMUTH KERNEL PCI NO MCFG: {text}")
            );
        }
        let cases = [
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
            no_mcfg_line(&AcpiError::Mcfg { at: 0x1000, error }).as_str(),
            "BISMUTH KERNEL PCI NO MCFG: the MCFG at 0x1000 fails its checksum"
        );
        // One whose stated length runs out of ACPI memory, refused before
        // its reader saw it.
        assert_eq!(
            no_mcfg_line(&AcpiError::Refused {
                name: acpi::Name::Mcfg,
                at: 0x1000,
                refusal: acpi::Refusal::NotAcpi
            })
            .as_str(),
            "BISMUTH KERNEL PCI NO MCFG: the MCFG at 0x1000 is not in ACPI memory"
        );
    }
}
