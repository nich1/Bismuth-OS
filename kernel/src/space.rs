//! The kernel's half of the address range, apart from the reads and writes
//! it takes (`docs/kernel.md`, "The kernel's own address tables"): what is
//! under each top-level entry, the top-level table the kernel builds for
//! itself from the boot stage's, what must lead where it did after the
//! switch, the device area and its refusals, the check of a device mapping,
//! of the page attribute table and of a register read, and the lines. `kernel/src/main.rs`
//! makes the reads and the switch, `kernel/src/device.rs` the mapping.
//!
//! The layout, one top-level entry (512 GiB) each:
//!
//! - 0 to 255, the lower half: empty. Programs will get it.
//! - 256, from `0xFFFF_8000_0000_0000`: the map of physical memory, built by
//!   the boot stage; the kernel keeps its lower tables as they are.
//! - 257, from `0xFFFF_8080_0000_0000`: the device area, the kernel's own,
//!   for mappings of devices' registers, handed out upward and never reused.
//! - 258 to 510: empty.
//! - 511, from `0xFFFF_FF80_0000_0000`: the kernel's image, its stack and
//!   guard page and the hand-off window, built by the boot stage; kept.
//!
//! This file has no hardware code, so `xtask` also compiles it on the
//! development machine (with `#[path]`) and runs the tests at the bottom.
//! Entry layouts are the Intel SDM vol. 3A ch. 4, "4-Level Paging and
//! 5-Level Paging": the table "Format of a PML4 Entry (PML4E) that
//! References a Page-Directory-Pointer Table".

// `xtask` tests the decisions; some helpers only the kernel calls.
#![cfg_attr(test, allow(dead_code))]

use bismuth_handoff::{PAGE_SIZE, Region};
use bismuth_paging::{Caching, LARGE_PAGE_SIZE, Permissions};

use crate::acpi::Line;
use crate::lend::LendOnce;

/// What one top-level entry maps: 512 GiB.
pub const TOP_SPAN: u64 = 1 << 39;
/// The top-level entry of the map of physical memory.
pub const MAP_ENTRY: u64 = 256;
/// The top-level entry of the device area.
pub const DEVICE_ENTRY: u64 = 257;
/// The top-level entry of the kernel's image, stack and hand-off window.
pub const KERNEL_ENTRY: u64 = 511;
/// Where the map of physical memory starts: the first address of the
/// kernel's half, the start of entry 256.
pub const MAP_BASE: u64 = 0xFFFF_8000_0000_0000;
/// Where the device area starts and ends: all of entry 257.
pub const DEVICE_BASE: u64 = MAP_BASE + TOP_SPAN;
pub const DEVICE_END: u64 = DEVICE_BASE + TOP_SPAN;
/// Physical addresses are at most 52 bits wide.
const PHYSICAL_LIMIT: u64 = 1 << 52;

/// The top-level entry `address` lies under: bits 47:39.
pub const fn top_entry(address: u64) -> u64 {
    (address >> 39) & 0x1FF
}

const _: () = assert!(top_entry(MAP_BASE) == MAP_ENTRY);
const _: () = assert!(top_entry(DEVICE_BASE) == DEVICE_ENTRY);
const _: () = assert!(top_entry(DEVICE_END - 1) == DEVICE_ENTRY);
const _: () = assert!(top_entry(bismuth_elf::place::KERNEL_BASE) == KERNEL_ENTRY);
const _: () = assert!(top_entry(bismuth_elf::place::HANDOFF_ADDRESS) == KERNEL_ENTRY);
const _: () = assert!(top_entry(bismuth_elf::place::STACK_GUARD) == KERNEL_ENTRY);

/// Present, bit 0 of every entry.
const PRESENT: u64 = 1;
/// Accessed, bit 5, which the processor sets when it uses an entry.
const ACCESSED: u64 = 1 << 5;

/// A way the kernel cannot run on its own top-level table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpaceError {
    /// The map of physical memory starts at this base, not at the start
    /// of top-level entry 256, so the layout does not hold.
    MapElsewhere(u64),
    /// The boot stage's top-level table has no present entry at this index,
    /// one of the two the kernel keeps.
    NotKept(u64),
    /// The boot stage's top-level table has a present entry at this index,
    /// in the kernel's half, other than the two the kernel keeps: nothing
    /// should be there.
    Unkept(u64),
    /// Before the switch, the lookup of this address is not what it must
    /// be: something the kernel needs is not mapped, or the guard page is.
    Before(u64),
    /// Something the kernel needs lies at this address, outside the two
    /// top-level entries it keeps.
    Outside(u64),
    /// The frame tracker had no frame for the table.
    NoFrame,
    /// The record of the kernel's table frames, this many runs, had no
    /// room for the table's frame.
    TablesFull(u64),
    /// The frame for the table, at this physical address, could not be
    /// lent.
    NotLent(u64),
    /// After the switch, CR3 does not hold the kernel's table, at this
    /// physical address.
    NotInCr3(u64),
    /// After the switch, the lookup of this address differs from before.
    Changed(u64),
    /// After the switch, the kernel's table's entry at this index, in the
    /// lower half, is not empty.
    LowerHalf(u64),
    /// After the switch, the kernel's table's entry at this index, in the
    /// kernel's half, is not what the kernel wrote.
    Entry(u64),
    /// A table, at this physical address, is outside the map.
    OutsideMap(u64),
}

/// A number an error line ends with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Value {
    /// A count or an index, printed in decimal.
    Count(u64),
    /// An address, printed in hexadecimal.
    Address(u64),
}

/// What went wrong, as the text after `BISMUTH KERNEL ADDRESS SPACE
/// ERROR: `, and the number to print after it, if there is one.
pub fn reason(error: SpaceError) -> (&'static str, Option<Value>) {
    use Value::{Address, Count};
    match error {
        SpaceError::MapElsewhere(at) => (
            "the map of physical memory is not at top-level entry 256 but at",
            Some(Address(at)),
        ),
        SpaceError::NotKept(index) => (
            "the boot stage's top-level table has no entry",
            Some(Count(index)),
        ),
        SpaceError::Unkept(index) => (
            "the boot stage's top-level table has an entry in the kernel's half besides 256 \
             and 511:",
            Some(Count(index)),
        ),
        SpaceError::Before(at) => (
            "before the switch the lookup is not what it must be at",
            Some(Address(at)),
        ),
        SpaceError::Outside(at) => (
            "something the kernel needs is outside the entries it keeps at",
            Some(Address(at)),
        ),
        SpaceError::NoFrame => ("no free frame for the top-level table", None),
        SpaceError::TablesFull(runs) => (
            "the record of the kernel's table frames is full, runs:",
            Some(Count(runs)),
        ),
        SpaceError::NotLent(at) => ("the table's frame may not be written at", Some(Address(at))),
        SpaceError::NotInCr3(at) => ("CR3 does not hold the kernel's table at", Some(Address(at))),
        SpaceError::Changed(at) => ("after the switch the lookup differs at", Some(Address(at))),
        SpaceError::LowerHalf(index) => (
            "a lower-half top-level entry is not empty:",
            Some(Count(index)),
        ),
        SpaceError::Entry(index) => (
            "a top-level entry is not what the kernel wrote:",
            Some(Count(index)),
        ),
        SpaceError::OutsideMap(at) => ("a table is outside the map at", Some(Address(at))),
    }
}

/// The two entries of the boot stage's top-level table the kernel keeps,
/// and how many present entries it drops.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Kept {
    /// Entry 256: the map of physical memory.
    pub map: u64,
    /// Entry 511: the kernel's image, stack and hand-off window.
    pub kernel: u64,
    /// The present entries of the lower half: the firmware's.
    pub dropped: u64,
}

/// What the kernel keeps of the boot stage's top-level table at physical
/// address `root`, whose entries `read` gives by index (`None` for a table
/// outside the map), for a map of physical memory at `base`. The map must
/// be at [`MAP_BASE`], entries 256 and 511 must be present, every other
/// present entry of the lower half is counted as dropped, and a present
/// entry of the kernel's half other than those two is refused: the layout
/// puts nothing there, so one would be a mistake of the boot stage's, not
/// something to drop quietly. The lower tables of the two kept
/// entries are the boot stage's, in frames the hand-off lists as the
/// kernel's.
pub fn kept(
    base: u64,
    root: u64,
    mut read: impl FnMut(u64) -> Option<u64>,
) -> Result<Kept, SpaceError> {
    if base != MAP_BASE {
        return Err(SpaceError::MapElsewhere(base));
    }
    let mut kept = Kept {
        map: 0,
        kernel: 0,
        dropped: 0,
    };
    for index in 0..512 {
        let entry = read(index).ok_or(SpaceError::OutsideMap(root))?;
        match index {
            MAP_ENTRY => kept.map = entry,
            KERNEL_ENTRY => kept.kernel = entry,
            _ if entry & PRESENT == 0 => {}
            _ if index < MAP_ENTRY => kept.dropped += 1,
            _ => return Err(SpaceError::Unkept(index)),
        }
    }
    for (index, entry) in [(MAP_ENTRY, kept.map), (KERNEL_ENTRY, kept.kernel)] {
        if entry & PRESENT == 0 {
            return Err(SpaceError::NotKept(index));
        }
    }
    Ok(kept)
}

/// Entry `index` of the kernel's own top-level table, as it is written
/// before the switch: the two kept entries exactly as the boot stage wrote
/// them, every other one empty.
pub fn root_entry(kept: &Kept, index: u64) -> u64 {
    match index {
        MAP_ENTRY => kept.map,
        KERNEL_ENTRY => kept.kernel,
        _ => 0,
    }
}

/// What the kernel must find on the other side of the switch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Needed {
    /// An address in the kernel's code.
    pub code: u64,
    /// The bases of the segment table and the interrupt table, as the
    /// processor holds them (`sgdt`, `sidt`).
    pub gdt: u64,
    pub idt: u64,
    /// The task state segment, and an address in each of the three
    /// emergency stacks.
    pub tss: u64,
    pub interrupt_stacks: [u64; 3],
    /// The map's base, how far it reaches, and the physical address of the
    /// frame tracker's block.
    pub map_base: u64,
    pub reach: u64,
    pub block: u64,
}

/// One address looked up on both sides of the switch, and whether it must
/// be mapped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Point {
    pub address: u64,
    pub mapped: bool,
}

/// How many points [`points`] gives.
pub const POINTS: usize = 35;

/// The addresses to look up before and after the switch: the code, every
/// page of the stack and the guard page below it (which must stay
/// missing), every page of the hand-off window, the descriptor tables and
/// the emergency stacks the fault path uses, and through the map physical
/// address 0, the last page below the reach and the tracker's block.
pub fn points(needed: &Needed) -> [Point; POINTS] {
    use bismuth_elf::place::{
        HANDOFF_ADDRESS, HANDOFF_PAGES, STACK_BOTTOM, STACK_GUARD, STACK_PAGES,
    };
    let mut points = [Point {
        address: 0,
        mapped: true,
    }; POINTS];
    let page = PAGE_SIZE;
    let stack = (0..STACK_PAGES).map(|i| (STACK_BOTTOM + i * page, true));
    let window = (0..HANDOFF_PAGES).map(|i| (HANDOFF_ADDRESS + i * page, true));
    let [first, second, third] = needed.interrupt_stacks;
    let fixed = [
        (needed.code, true),
        (STACK_GUARD, false),
        (needed.gdt, true),
        (needed.idt, true),
        (needed.tss, true),
        (first, true),
        (second, true),
        (third, true),
        (needed.map_base, true),
        (needed.map_base + needed.reach - page, true),
        (needed.map_base + needed.block, true),
    ];
    for (slot, (address, mapped)) in points
        .iter_mut()
        .zip(fixed.into_iter().chain(stack).chain(window))
    {
        *slot = Point { address, mapped };
    }
    points
}

/// Checks that every point that must be mapped lies under one of the two
/// top-level entries the kernel keeps: otherwise the first use of it after
/// the switch would fault, and if it is the interrupt table, the task state
/// segment or an emergency stack, that fault could not be delivered.
pub fn check_needed(points: &[Point]) -> Result<(), SpaceError> {
    match points.iter().find(|point| {
        point.mapped && ![MAP_ENTRY, KERNEL_ENTRY].contains(&top_entry(point.address))
    }) {
        Some(point) => Err(SpaceError::Outside(point.address)),
        None => Ok(()),
    }
}

/// A lookup's result: where an address leads and what it allows.
pub type Found = Option<(u64, Permissions)>;

/// Checks the lookups made before the switch: each point mapped exactly
/// when it must be.
pub fn check_before(points: &[Point], before: &[Found]) -> Result<(), SpaceError> {
    match points
        .iter()
        .zip(before)
        .find(|(point, found)| point.mapped != found.is_some())
    {
        Some((point, _)) => Err(SpaceError::Before(point.address)),
        None => Ok(()),
    }
}

/// Checks the lookups made after the switch against those made before:
/// each the same physical address with the same permissions, or missing
/// on both sides.
pub fn check_after(points: &[Point], before: &[Found], after: &[Found]) -> Result<(), SpaceError> {
    match points
        .iter()
        .zip(before.iter().zip(after))
        .find(|(_, (before, after))| before != after)
    {
        Some((point, _)) => Err(SpaceError::Changed(point.address)),
        None => Ok(()),
    }
}

/// Checks the kernel's top-level table at physical address `root` as the
/// processor now uses it, its entries read by index with `read`: every
/// lower-half entry empty, and in the kernel's half the two kept entries
/// as written (the processor may set their accessed bit) and every other
/// one empty.
pub fn check_root(
    kept: &Kept,
    root: u64,
    mut read: impl FnMut(u64) -> Option<u64>,
) -> Result<(), SpaceError> {
    for index in 0..512 {
        let entry = read(index).ok_or(SpaceError::OutsideMap(root))?;
        if index < MAP_ENTRY {
            if entry != 0 {
                return Err(SpaceError::LowerHalf(index));
            }
        } else if entry & !ACCESSED != root_entry(kept, index) & !ACCESSED {
            return Err(SpaceError::Entry(index));
        }
    }
    Ok(())
}

/// What the kernel reports once it runs on its own table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Switched {
    /// The table's physical address.
    pub root: u64,
    /// The boot stage's lower-half entries it dropped.
    pub dropped: u64,
    /// The addresses looked up on both sides.
    pub checked: u64,
    /// The frames it took from the tracker.
    pub frames: u64,
}

/// `BISMUTH KERNEL ADDRESS SPACE root=<address> dropped=<n> checked=<n>
/// frames=<n>`.
pub fn switch_line(switched: &Switched) -> Line {
    let mut line = Line::new("BISMUTH KERNEL ADDRESS SPACE root=");
    line.push_hex(switched.root)
        .push(" dropped=")
        .push_decimal(switched.dropped)
        .push(" checked=")
        .push_decimal(switched.checked)
        .push(" frames=")
        .push_decimal(switched.frames);
    line
}

/// `start` and then the reason and its number.
fn error_line(start: &str, (text, value): (&str, Option<Value>)) -> Line {
    let mut line = Line::new(start);
    line.push(text);
    match value {
        Some(Value::Count(count)) => {
            line.push(" ").push_decimal(count);
        }
        Some(Value::Address(at)) => {
            line.push(" ").push_hex(at);
        }
        None => {}
    }
    line
}

/// `BISMUTH KERNEL ADDRESS SPACE ERROR: ` and the reason.
pub fn switch_error_line(error: SpaceError) -> Line {
    error_line("BISMUTH KERNEL ADDRESS SPACE ERROR: ", reason(error))
}

/// A record of ranges of addresses, each from its start up to its end, in
/// a table of at most `N` entries and no heap: sorted, never overlapping,
/// and a range added next to one already there joins it, so a run of
/// neighbouring ranges takes one entry however long it is. Nothing is ever
/// taken out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ranges<const N: usize> {
    entries: [(u64, u64); N],
    count: usize,
}

/// Why [`Ranges::add`] refused a range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// The range is empty or ends before it starts.
    Empty,
    /// The range holds this address, which the record already holds.
    Overlap(u64),
    /// The range touches none already there, and every entry is in use.
    Full,
}

impl<const N: usize> Ranges<N> {
    /// An empty record.
    pub const fn new() -> Self {
        Ranges {
            entries: [(0, 0); N],
            count: 0,
        }
    }

    /// The entries in use, in address order.
    fn used(&self) -> &[(u64, u64)] {
        self.entries.get(..self.count).unwrap_or_default()
    }

    /// How many entries are in use.
    #[cfg(test)]
    pub fn entries(&self) -> usize {
        self.count
    }

    /// The first address from `start` up to `end` that the record holds,
    /// if there is one.
    pub fn overlap(&self, start: u64, end: u64) -> Option<u64> {
        self.used()
            .iter()
            .find(|&&(first, last)| first < end && start < last)
            .map(|&(first, _)| first.max(start))
    }

    /// Whether the record holds `address`.
    pub fn holds(&self, address: u64) -> bool {
        self.used()
            .iter()
            .any(|&(first, last)| first <= address && address < last)
    }

    /// Why the range from `start` up to `end` could not be added, if it
    /// could not: empty, overlapping, or touching no entry with none free.
    /// Changes nothing.
    pub fn check(&self, start: u64, end: u64) -> Result<(), Refusal> {
        if end <= start {
            return Err(Refusal::Empty);
        }
        if let Some(at) = self.overlap(start, end) {
            return Err(Refusal::Overlap(at));
        }
        let touches = self
            .used()
            .iter()
            .any(|&(first, last)| last == start || first == end);
        if !touches && self.count >= N {
            return Err(Refusal::Full);
        }
        Ok(())
    }

    /// Adds the range from `start` up to `end`, joined with the entries it
    /// touches, or refuses it as [`Ranges::check`] does, changing nothing.
    pub fn add(&mut self, start: u64, end: u64) -> Result<(), Refusal> {
        self.check(start, end)?;
        let count = self.count;
        // Where it goes: after every entry that starts below it, so between
        // the entry before (`at - 1`), which ends at or before `start`, and
        // the one at `at`, which starts at or after `end`.
        let at = self
            .used()
            .iter()
            .take_while(|&&(first, _)| first < start)
            .count();
        let joins_before = at
            .checked_sub(1)
            .and_then(|i| self.entries.get(i))
            .is_some_and(|&(_, last)| last == start);
        let joins_after = self.used().get(at).is_some_and(|&(first, _)| first == end);
        // `check` found no overlap and, when it joins nothing, a free
        // entry, so every slice below exists; a missing one changes nothing.
        match (joins_before, joins_after) {
            (true, true) => {
                // It fills the gap between two entries: they become one,
                // and the entries after move down one.
                if let Some(both) = self.entries.get_mut(at - 1..count) {
                    if let [before, after, ..] = both {
                        before.1 = after.1;
                    }
                    if let Some(rest) = both.get_mut(1..) {
                        rest.rotate_left(1);
                    }
                    self.count = count - 1;
                }
            }
            (true, false) => {
                if let Some(before) = self.entries.get_mut(at - 1) {
                    before.1 = end;
                }
            }
            (false, true) => {
                if let Some(after) = self.entries.get_mut(at) {
                    after.0 = start;
                }
            }
            (false, false) => {
                // A new entry: the ones from `at` move up one.
                if let Some(tail) = self.entries.get_mut(at..=count) {
                    tail.rotate_right(1);
                    if let Some(first) = tail.first_mut() {
                        *first = (start, end);
                    }
                    self.count = count + 1;
                }
            }
        }
        Ok(())
    }
}

/// How many separate physical ranges the device area records: QEMU's
/// machine maps five (the local and I/O interrupt controllers, the HPET,
/// the buses walked, which lie side by side and join, and the frame
/// buffer).
pub const MAPPINGS: usize = 32;

/// The part of the device area not handed out yet: from `next` to
/// [`DEVICE_END`], and the physical ranges mapped into the rest so far,
/// whole pages, so that no device is mapped twice. Addresses go upward and
/// are never handed out twice; nothing is ever unmapped. Not `Copy` or
/// `Clone`: a copy would be a second record, and what was mapped through
/// one would be missing from the other. Outside the tests there is one,
/// the kernel's, lent once by [`device_area`]: nothing else makes one.
#[derive(Debug, PartialEq, Eq)]
pub struct DeviceArea {
    next: u64,
    mapped: Ranges<MAPPINGS>,
}

impl DeviceArea {
    /// The whole area, nothing handed out or mapped: what the kernel's one
    /// starts as. Private, so that outside the tests no other is made.
    const fn empty() -> DeviceArea {
        DeviceArea {
            next: DEVICE_BASE,
            mapped: Ranges::new(),
        }
    }

    /// A device area of a test's own, which maps nothing real.
    #[cfg(test)]
    pub const fn new() -> DeviceArea {
        DeviceArea::empty()
    }

    /// How many separate physical ranges are recorded as mapped.
    #[cfg(test)]
    pub fn ranges(&self) -> usize {
        self.mapped.entries()
    }
}

/// The kernel's device area, in static memory rather than in
/// `kernel_main`'s frame. Its first word is [`DEVICE_BASE`], so its 528
/// bytes (536 with the flag) are in the kernel's file, not zeroed when it
/// is loaded.
static DEVICE_AREA: LendOnce<DeviceArea> = LendOnce::new(DeviceArea::empty());

/// The kernel's device area, the first time it is asked for; `None` every
/// time after. With the constructor private, this loan is the one device
/// area there is outside the tests, so every device mapping is recorded in
/// it, and a page it records is mapped once.
pub fn device_area() -> Option<&'static mut DeviceArea> {
    DEVICE_AREA.take()
}

/// A device range [`plan`] accepted. Only this module can construct or
/// change it; callers can read the validated values through its accessors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Planned {
    virtual_start: u64,
    physical_start: u64,
    length: u64,
    address: u64,
}

impl Planned {
    /// Where the first page goes in the device area.
    pub fn virtual_start(&self) -> u64 {
        self.virtual_start
    }

    /// The physical address of the first whole page.
    pub fn physical_start(&self) -> u64 {
        self.physical_start
    }

    /// How many bytes of whole pages the range occupies.
    pub fn length(&self) -> u64 {
        self.length
    }

    /// The device-area address of the first byte asked for.
    pub fn address(&self) -> u64 {
        self.address
    }
}

/// A way a device range is refused, or its mapping failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceError {
    /// The range from this address is empty.
    Empty(u64),
    /// The range from this address, rounded out to pages, wraps past the
    /// top of the address range.
    Wraps(u64),
    /// The range from this address reaches past 2^52, the most physical
    /// memory x86-64 can address.
    TooHigh(u64),
    /// The range overlaps memory the map covers at this address.
    Covered(u64),
    /// The range shares the 2 MiB block holding this address with memory
    /// the map covers, so the map already reaches it, write-back.
    InMap(u64),
    /// The range overlaps a device mapped before at this physical address:
    /// mapping it would make a second view of the same device.
    Mapped(u64),
    /// The record of what is mapped is full, this many separate ranges, and
    /// the range joins none of them.
    RecordFull(u64),
    /// The range, this many pages, does not fit what is left of the device
    /// area.
    NoRoom(u64),
    /// Another plan advanced the device area after this plan was made.
    StalePlan,
    /// The record of the kernel's table frames is full, this many runs,
    /// and the frame for a table joins none of them.
    TablesFull(u64),
    /// The frame tracker had no frame for a table.
    NoFrame,
    /// A table, at this physical address, could not be lent.
    NotLent(u64),
    /// The table builder refused the mapping at this address.
    Refused(u64),
    /// The page at this address of the device area does not lead where it
    /// was mapped to, readable, writable, not executable and uncached.
    NotAsMapped(u64),
    /// The page attribute table, this value, does not make entry 3
    /// uncached.
    Pat(u64),
    /// The four bytes from this offset do not lie wholly inside the bytes
    /// the mapping was asked for.
    Register(u64),
    /// The register read would be at this address, not a multiple of 4.
    Unaligned(u64),
}

/// What went wrong, as the text after `BISMUTH KERNEL DEVICE ERROR: `,
/// and the number to print after it, if there is one.
pub fn device_reason(error: DeviceError) -> (&'static str, Option<Value>) {
    use Value::{Address, Count};
    match error {
        DeviceError::Empty(at) => ("the range is empty at", Some(Address(at))),
        DeviceError::Wraps(at) => ("the range wraps past the top at", Some(Address(at))),
        DeviceError::TooHigh(at) => ("the range reaches past 2^52 from", Some(Address(at))),
        DeviceError::Covered(at) => (
            "the range overlaps memory the map covers at",
            Some(Address(at)),
        ),
        DeviceError::InMap(at) => (
            "the range shares a 2 MiB block the map maps at",
            Some(Address(at)),
        ),
        DeviceError::Mapped(at) => (
            "the range overlaps a device mapped before at",
            Some(Address(at)),
        ),
        DeviceError::RecordFull(ranges) => (
            "the record of device mappings is full, ranges:",
            Some(Count(ranges)),
        ),
        DeviceError::StalePlan => (
            "the device area has advanced since the mapping was planned",
            None,
        ),
        DeviceError::NoRoom(pages) => (
            "the range does not fit what is left of the device area, pages:",
            Some(Count(pages)),
        ),
        DeviceError::TablesFull(runs) => (
            "the record of the kernel's table frames is full, runs:",
            Some(Count(runs)),
        ),
        DeviceError::NoFrame => ("no free frame for a table", None),
        DeviceError::NotLent(at) => ("a table may not be written at", Some(Address(at))),
        DeviceError::Refused(at) => (
            "the table builder refused the mapping at",
            Some(Address(at)),
        ),
        DeviceError::NotAsMapped(at) => (
            "the page is not mapped as it should be at",
            Some(Address(at)),
        ),
        DeviceError::Pat(pat) => (
            "the page attribute table does not make entry 3 uncached:",
            Some(Address(pat)),
        ),
        DeviceError::Register(offset) => ("the register may not be read at", Some(Address(offset))),
        DeviceError::Unaligned(at) => ("the register is not 4-byte aligned at", Some(Address(at))),
    }
}

/// The address of the 32-bit register `offset` bytes from `address`, the
/// first byte of a device mapping that was asked for `length` bytes, or
/// why it may not be read: [`DeviceError::Register`] unless the four bytes
/// lie wholly inside those `length` bytes (not merely inside the pages
/// mapped, which reach further) and their address does not wrap, then
/// [`DeviceError::Unaligned`] unless that address is a multiple of 4. The
/// address, not the offset, is what must be aligned: a range may start on
/// any byte, and a read at an unaligned address would break
/// `read_volatile`'s alignment rule.
pub fn register_at(address: u64, length: u64, offset: u64) -> Result<u64, DeviceError> {
    let at = offset
        .checked_add(4)
        .filter(|&end| end <= length)
        .and_then(|_| address.checked_add(offset))
        .ok_or(DeviceError::Register(offset))?;
    if !at.is_multiple_of(4) {
        return Err(DeviceError::Unaligned(at));
    }
    Ok(at)
}

/// Decides where the `length` bytes of device memory from physical
/// address `start` go in what is left of `area`, rounded out to whole
/// pages, without changing anything. Refused, in this order: an empty
/// range; one whose end, rounded up to a page, wraps; one reaching past
/// 2^52; one that overlaps a region of `regions` of a kind the map covers
/// ([`Kind::in_physical_map`]); one that shares a 2 MiB block below the
/// map's `reach` with such a region, which the map maps whole
/// (`docs/boot.md`, "The map of physical memory"), so a second mapping,
/// uncached, would give those bytes two memory types, which the SDM
/// advises against ("Memory Cache Control", "Programming the PAT"); one
/// whose pages overlap a device range mapped before, which would make a
/// second view of that device ([`DeviceError::Mapped`]); one the record of
/// mapped ranges has no room for ([`DeviceError::RecordFull`]: it joins no
/// range recorded and all [`MAPPINGS`] entries are in use); and one that
/// does not fit.
pub fn plan(
    area: &DeviceArea,
    regions: impl Iterator<Item = Region> + Clone,
    reach: u64,
    start: u64,
    length: u64,
) -> Result<Planned, DeviceError> {
    if length == 0 {
        return Err(DeviceError::Empty(start));
    }
    let first = start & !(PAGE_SIZE - 1);
    let end = start
        .checked_add(length)
        .and_then(|end| end.checked_next_multiple_of(PAGE_SIZE))
        .ok_or(DeviceError::Wraps(start))?;
    if end > PHYSICAL_LIMIT {
        return Err(DeviceError::TooHigh(start));
    }
    let covered = regions
        .clone()
        .filter(|region| region.kind.in_physical_map());
    if let Some(region) = covered
        .clone()
        .find(|region| region.start < end && first < region.end())
    {
        return Err(DeviceError::Covered(region.start.max(first)));
    }
    // The 2 MiB blocks the range touches that lie below the reach, and the
    // first of them a covered region also touches.
    let blocks = (first & !(LARGE_PAGE_SIZE - 1)..end.min(reach)).step_by(LARGE_PAGE_SIZE as usize);
    for block in blocks {
        let block_end = block + LARGE_PAGE_SIZE;
        if covered
            .clone()
            .any(|region| region.start < block_end && block < region.end())
        {
            return Err(DeviceError::InMap(block.max(first)));
        }
    }
    recorded(&area.mapped, first, end)?;
    let pages = (end - first) / PAGE_SIZE;
    if end - first > DEVICE_END - area.next {
        return Err(DeviceError::NoRoom(pages));
    }
    Ok(Planned {
        virtual_start: area.next,
        physical_start: first,
        length: end - first,
        address: area.next + (start - first),
    })
}

/// The record's refusal of the pages from `first` up to `end`, as a
/// device error.
fn recorded<const N: usize>(mapped: &Ranges<N>, first: u64, end: u64) -> Result<(), DeviceError> {
    mapped
        .check(first, end)
        .map_err(|refusal| record_error::<N>(refusal, first))
}

/// A refusal of the record's as a device error, for the range from
/// `first`.
fn record_error<const N: usize>(refusal: Refusal, first: u64) -> DeviceError {
    match refusal {
        // `plan` refused an empty range first.
        Refusal::Empty => DeviceError::Empty(first),
        Refusal::Overlap(at) => DeviceError::Mapped(at),
        Refusal::Full => DeviceError::RecordFull(N as u64),
    }
}

/// Hands `planned`'s addresses out of `area` for good and records its
/// physical pages as mapped, whether or not the mapping then succeeds, so
/// a page mapped before a failure is never handed out or mapped again.
/// Refuses a stale starting address before checking the remaining room or
/// the physical range. A refusal leaves both the cursor and record unchanged.
pub fn commit(area: &mut DeviceArea, planned: &Planned) -> Result<(), DeviceError> {
    if planned.virtual_start != area.next {
        return Err(DeviceError::StalePlan);
    }
    if planned.length > DEVICE_END - area.next {
        return Err(DeviceError::NoRoom(planned.length / PAGE_SIZE));
    }
    let end = planned
        .physical_start
        .checked_add(planned.length)
        .ok_or(DeviceError::Wraps(planned.physical_start))?;
    area.mapped
        .add(planned.physical_start, end)
        .map_err(|refusal| record_error::<MAPPINGS>(refusal, planned.physical_start))?;
    area.next = planned.virtual_start + planned.length;
    Ok(())
}

/// What a device mapping's pages must look up to: readable and writable,
/// never executable.
pub const DEVICE_PERMISSIONS: Permissions = Permissions {
    write: true,
    execute: false,
};

/// Checks what the page `offset` bytes into `planned`'s mapping looked up
/// to with `bismuth_paging::translate_caching`: its own physical page,
/// readable, writable, not executable, uncached.
pub fn check_mapped(
    planned: &Planned,
    offset: u64,
    found: Option<(u64, Permissions, Option<Caching>)>,
) -> Result<(), DeviceError> {
    let wanted = (
        planned.physical_start + offset,
        DEVICE_PERMISSIONS,
        Some(Caching::Uncached),
    );
    if found == Some(wanted) {
        Ok(())
    } else {
        Err(DeviceError::NotAsMapped(planned.virtual_start + offset))
    }
}

/// The memory type PAT entry `index` (0 to 7) holds in the value of
/// `IA32_PAT`: its byte's low three bits (SDM vol. 3A, chapter "Memory
/// Cache Control", "IA32_PAT MSR"; the upper five bits of each byte are
/// reserved).
pub fn pat_type(pat: u64, index: u64) -> u8 {
    (pat >> ((index & 7) * 8)) as u8 & 0b111
}

/// The memory type UC, strong uncached ("Memory Cache Control", the table
/// of memory types that can be encoded in the PAT).
pub const UNCACHED: u8 = 0;

/// Checks that the page attribute table makes the entry the library's
/// [`Caching::Uncached`] picks, entry 3 (write-through and cache-disable
/// set, PAT clear), strong uncached. The processor starts with it so; this
/// catches firmware that changed it.
pub fn check_pat(pat: u64) -> Result<(), DeviceError> {
    if pat_type(pat, 3) == UNCACHED {
        Ok(())
    } else {
        Err(DeviceError::Pat(pat))
    }
}

/// What the kernel reports once it has mapped the local interrupt
/// controller and read its version register.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeviceReport {
    /// The controller's physical address and where it is mapped.
    pub physical: u64,
    pub address: u64,
    /// The version register as read.
    pub register: u32,
    /// `IA32_PAT` as read.
    pub pat: u64,
    /// The frames the mapping took for tables, and the frames in use after
    /// it.
    pub frames: u64,
    pub in_use: u64,
}

/// `BISMUTH KERNEL DEVICE lapic=<address> at=<address> register=<value>
/// version=<value> entries=<n> pat=<value> frames=<n> in-use=<n>`: the
/// version register's raw value, then its version (bits 7:0) and its
/// number of local vector table entries (bits 23:16, plus one) as the
/// `bismuth-apic` library reads them.
pub fn device_line(report: &DeviceReport) -> Line {
    let version = bismuth_apic::LocalVersion::read(report.register);
    let mut line = Line::new("BISMUTH KERNEL DEVICE lapic=");
    line.push_hex(report.physical)
        .push(" at=")
        .push_hex(report.address)
        .push(" register=")
        .push_hex(u64::from(report.register))
        .push(" version=")
        .push_hex(u64::from(version.version))
        .push(" entries=")
        .push_decimal(u64::from(version.max_lvt_entry) + 1)
        .push(" pat=")
        .push_hex(report.pat)
        .push(" frames=")
        .push_decimal(report.frames)
        .push(" in-use=")
        .push_decimal(report.in_use);
    line
}

/// `BISMUTH KERNEL DEVICE ERROR: ` and the reason.
pub fn device_error_line(error: DeviceError) -> Line {
    error_line("BISMUTH KERNEL DEVICE ERROR: ", device_reason(error))
}

#[cfg(test)]
mod tests {
    use super::*;
    use bismuth_handoff::Kind;

    const MIB: u64 = 1 << 20;

    fn region(start: u64, pages: u64, kind: Kind) -> Region {
        Region { start, pages, kind }
    }

    /// Like QEMU with 256 MiB, in short: usable memory to 256 MiB with
    /// reserved memory sharing a block at 0xF6ED000, the PCI Express
    /// window at 3.5 GiB and a device region at 0xFFC00000; the local
    /// interrupt controller at 0xFEE00000 is not listed.
    fn regions() -> [Region; 5] {
        [
            region(0, 0xF6ED, Kind::Usable),
            region(0xF6E_D000, 128, Kind::Reserved),
            region(0xF76_D000, 0x893, Kind::Usable),
            region(0xE000_0000, 0x1_0000, Kind::Reserved),
            region(0xFFC0_0000, 1024, Kind::Device),
        ]
    }

    const REACH: u64 = 256 * MIB;

    fn plan_of(area: &DeviceArea, start: u64, length: u64) -> Result<Planned, DeviceError> {
        plan(area, regions().into_iter(), REACH, start, length)
    }

    #[test]
    fn the_layout_is_one_top_level_entry_each() {
        assert_eq!(MAP_BASE, 0xFFFF_8000_0000_0000);
        assert_eq!(DEVICE_BASE, 0xFFFF_8080_0000_0000);
        assert_eq!(DEVICE_END, 0xFFFF_8100_0000_0000);
        assert_eq!(top_entry(0xFFFF_FFFF_8000_0000), 511);
        assert_eq!(top_entry(0xFFFF_FF80_0000_0000), 511);
        assert_eq!(top_entry(0xFFFF_FF7F_FFFF_FFFF), 510);
        assert_eq!(top_entry(0x0000_7FFF_FFFF_FFFF), 255);
        assert_eq!(top_entry(0), 0);
    }

    /// A boot stage's top-level table: the firmware's entry 0, the map at
    /// 256 and the kernel at 511, with their accessed bits set.
    fn boot_table() -> [u64; 512] {
        let mut table = [0; 512];
        table[0] = 0x7F_0000 | 0x23;
        table[256] = 0x1234_5000 | 0x23;
        table[511] = 0x1234_6000 | 0x23;
        table
    }

    #[test]
    fn the_kernel_keeps_entries_256_and_511_and_drops_the_rest() {
        let mut table = boot_table();
        let read = |table: [u64; 512]| move |index: u64| Some(table[index as usize]);
        let kept_now = kept(MAP_BASE, ROOT, read(table)).unwrap();
        assert_eq!(
            kept_now,
            Kept {
                map: 0x1234_5023,
                kernel: 0x1234_6023,
                dropped: 1
            }
        );
        for index in 0..512 {
            let expected = match index {
                256 => 0x1234_5023,
                511 => 0x1234_6023,
                _ => 0,
            };
            assert_eq!(root_entry(&kept_now, index), expected, "{index}");
        }
        // Every other present entry of the lower half counts; an entry not
        // present does not, whatever else it holds.
        table[255] = 0x9000 | 1;
        table[1] = 0x9000;
        table[300] = 0x9000;
        assert_eq!(kept(MAP_BASE, ROOT, read(table)).unwrap().dropped, 2);
        // A present entry of the kernel's half other than 256 and 511 is
        // refused, at either end of it.
        for index in [257, 300, 510] {
            let mut table = boot_table();
            table[index] = 0x9000 | 1;
            assert_eq!(
                kept(MAP_BASE, ROOT, read(table)),
                Err(SpaceError::Unkept(index as u64)),
                "{index}"
            );
        }
        // The map elsewhere, a kept entry missing, a table outside the map.
        assert_eq!(
            kept(DEVICE_BASE, ROOT, read(boot_table())),
            Err(SpaceError::MapElsewhere(DEVICE_BASE))
        );
        for index in [256, 511] {
            let mut table = boot_table();
            table[index] &= !1;
            assert_eq!(
                kept(MAP_BASE, ROOT, read(table)),
                Err(SpaceError::NotKept(index as u64))
            );
        }
        assert_eq!(
            kept(MAP_BASE, ROOT, |index| (index != 7).then_some(0)),
            Err(SpaceError::OutsideMap(ROOT))
        );
    }

    /// The physical address of the boot stage's top-level table in the
    /// tests.
    const ROOT: u64 = 0x7E_F000;

    fn needed() -> Needed {
        Needed {
            code: 0xFFFF_FFFF_8000_1040,
            gdt: 0xFFFF_FFFF_8000_3000,
            idt: 0xFFFF_FFFF_8000_4000,
            tss: 0xFFFF_FFFF_8000_3080,
            interrupt_stacks: [
                0xFFFF_FFFF_8000_8FF8,
                0xFFFF_FFFF_8000_CFF8,
                0xFFFF_FFFF_8001_0FF8,
            ],
            map_base: MAP_BASE,
            reach: REACH,
            block: 0x10_0000,
        }
    }

    #[test]
    fn the_points_cover_what_the_kernel_needs_and_the_guard_page() {
        use bismuth_elf::place::{HANDOFF_ADDRESS, STACK_BOTTOM, STACK_GUARD, STACK_TOP};
        let points = points(&needed());
        let addresses: Vec<u64> = points.iter().map(|point| point.address).collect();
        // Every stack page, every window page, once each.
        for page in (STACK_BOTTOM..STACK_TOP).step_by(4096) {
            assert_eq!(
                addresses.iter().filter(|&&a| a == page).count(),
                1,
                "{page:#x}"
            );
        }
        for page in (HANDOFF_ADDRESS..HANDOFF_ADDRESS + 8 * 4096).step_by(4096) {
            assert!(addresses.contains(&page), "{page:#x}");
        }
        for address in [
            0xFFFF_FFFF_8000_1040,
            0xFFFF_FFFF_8000_3000,
            0xFFFF_FFFF_8000_4000,
            0xFFFF_FFFF_8000_3080,
            0xFFFF_FFFF_8001_0FF8,
            MAP_BASE,
            MAP_BASE + REACH - 4096,
            MAP_BASE + 0x10_0000,
        ] {
            assert!(addresses.contains(&address), "{address:#x}");
        }
        // Only the guard page must be missing.
        let missing: Vec<u64> = points
            .iter()
            .filter(|point| !point.mapped)
            .map(|point| point.address)
            .collect();
        assert_eq!(missing, [STACK_GUARD]);
        assert!(addresses.iter().all(|&address| address != 0));
        assert_eq!(check_needed(&points), Ok(()));
    }

    #[test]
    fn something_needed_outside_the_kept_entries_is_refused() {
        // The interrupt table in the firmware's lower half, the task state
        // segment under 510, a stack in the device area.
        for (change, address) in [
            (0usize, 0x7F00_0000u64),
            (1, 0xFFFF_FF7F_FFFF_F000),
            (2, DEVICE_BASE),
        ] {
            let mut needed = needed();
            match change {
                0 => needed.idt = address,
                1 => needed.tss = address,
                _ => needed.interrupt_stacks[1] = address,
            }
            assert_eq!(
                check_needed(&points(&needed)),
                Err(SpaceError::Outside(address))
            );
        }
        // The guard page is not needed, so where it is does not matter here.
        let guard = [Point {
            address: 0x1000,
            mapped: false,
        }];
        assert_eq!(check_needed(&guard), Ok(()));
    }

    const RW: Permissions = Permissions {
        write: true,
        execute: false,
    };
    const RX: Permissions = Permissions {
        write: false,
        execute: true,
    };

    #[test]
    fn the_lookups_must_be_the_same_on_both_sides() {
        let points = points(&needed());
        let before: Vec<Found> = points
            .iter()
            .enumerate()
            .map(|(i, point)| point.mapped.then_some((0x10_0000 + i as u64 * 4096, RW)))
            .collect();
        assert_eq!(check_before(&points, &before), Ok(()));
        assert_eq!(check_after(&points, &before, &before), Ok(()));
        // Something needed missing, or the guard page mapped, before.
        let mut wrong = before.clone();
        wrong[0] = None;
        assert_eq!(
            check_before(&points, &wrong),
            Err(SpaceError::Before(points[0].address))
        );
        let guard = points.iter().position(|point| !point.mapped).unwrap();
        let mut wrong = before.clone();
        wrong[guard] = Some((0x1000, RW));
        assert_eq!(
            check_before(&points, &wrong),
            Err(SpaceError::Before(points[guard].address))
        );
        // After: another frame, other permissions, gone, or the guard page
        // appearing.
        for (at, value) in [
            (3, Some((0x9999_0000, RW))),
            (4, Some((0x10_0000 + 4 * 4096, RX))),
            (34, None),
            (guard, Some((0x1000, RW))),
        ] {
            let mut after = before.clone();
            after[at] = value;
            assert_eq!(
                check_after(&points, &before, &after),
                Err(SpaceError::Changed(points[at].address)),
                "{at}"
            );
        }
    }

    #[test]
    fn the_new_table_has_only_the_kept_entries() {
        let kept = kept(MAP_BASE, ROOT, |index| Some(boot_table()[index as usize])).unwrap();
        let written: Vec<u64> = (0..512).map(|index| root_entry(&kept, index)).collect();
        let read = |table: Vec<u64>| move |index: u64| Some(table[index as usize]);
        let new = 0x10_5000;
        assert_eq!(check_root(&kept, new, read(written.clone())), Ok(()));
        // The accessed bit the processor may set changes nothing.
        let mut accessed = written.clone();
        accessed[256] |= ACCESSED;
        accessed[511] &= !ACCESSED;
        assert_eq!(check_root(&kept, new, read(accessed)), Ok(()));
        // A lower-half entry, even not present; an extra upper-half entry;
        // a kept entry changed.
        for (index, value, error) in [
            (0, 0x7F_0023, SpaceError::LowerHalf(0)),
            (255, 0x2, SpaceError::LowerHalf(255)),
            (257, 0x9000 | 0x3, SpaceError::Entry(257)),
            (510, 0x1, SpaceError::Entry(510)),
            (256, 0x1234_5003 | 1 << 63, SpaceError::Entry(256)),
            (511, 0x1234_7023, SpaceError::Entry(511)),
        ] {
            let mut table = written.clone();
            table[index] = value;
            assert_eq!(check_root(&kept, new, read(table)), Err(error), "{index}");
        }
        assert_eq!(
            check_root(&kept, new, |index| {
                (index != 300).then(|| written[index as usize])
            }),
            Err(SpaceError::OutsideMap(new))
        );
    }

    #[test]
    fn the_kernels_device_area_is_lent_once_and_whole() {
        let area = device_area().expect("the first request");
        assert_eq!(*area, DeviceArea::new());
        assert_eq!((area.next, area.ranges()), (DEVICE_BASE, 0));
        assert!(device_area().is_none());
    }

    #[test]
    fn a_device_range_is_rounded_out_to_pages_and_handed_out_upward() {
        let mut area = DeviceArea::new();
        assert_eq!(area.next, DEVICE_BASE);
        // The local interrupt controller: one page.
        let lapic = plan_of(&area, 0xFEE0_0000, 0x400).unwrap();
        assert_eq!(
            lapic,
            Planned {
                virtual_start: DEVICE_BASE,
                physical_start: 0xFEE0_0000,
                length: 4096,
                address: DEVICE_BASE,
            }
        );
        // Planning changes nothing.
        assert_eq!(area.next, DEVICE_BASE);
        commit(&mut area, &lapic).unwrap();
        assert_eq!(area.next, DEVICE_BASE + 4096);
        // A range across a page boundary, not starting on one: two pages,
        // the address of the first byte asked for.
        let across = plan_of(&area, 0xFEC0_0FF0, 0x20).unwrap();
        assert_eq!(
            across,
            Planned {
                virtual_start: DEVICE_BASE + 4096,
                physical_start: 0xFEC0_0000,
                length: 2 * 4096,
                address: DEVICE_BASE + 4096 + 0xFF0,
            }
        );
        commit(&mut area, &across).unwrap();
        assert_eq!(area.next, DEVICE_BASE + 3 * 4096);
        // One byte, and exactly one page.
        assert_eq!(plan_of(&area, 0x1_0000_0FFF, 1).unwrap().length, 4096);
        assert_eq!(plan_of(&area, 0x1_0000_0000, 4096).unwrap().length, 4096);
        // At the reach, just past the last covered byte, in a block the
        // map does not map.
        assert_eq!(
            plan_of(&area, REACH, 4096).map(|p| p.physical_start),
            Ok(REACH)
        );
    }

    #[test]
    fn plan_accessors_preserve_the_validated_range() {
        let mut area = DeviceArea::new();
        let first = plan_of(&area, 0xFEE0_0000, 0x400).unwrap();
        assert_eq!(first.virtual_start(), DEVICE_BASE);
        assert_eq!(first.physical_start(), 0xFEE0_0000);
        assert_eq!(first.length(), PAGE_SIZE);
        assert_eq!(first.address(), DEVICE_BASE);
        commit(&mut area, &first).unwrap();

        let across = plan_of(&area, 0xFEC0_0FF0, 0x20).unwrap();
        assert_eq!(across.virtual_start(), DEVICE_BASE + PAGE_SIZE);
        assert_eq!(across.physical_start(), 0xFEC0_0000);
        assert_eq!(across.length(), 2 * PAGE_SIZE);
        assert_eq!(across.address(), DEVICE_BASE + PAGE_SIZE + 0xFF0);
    }

    #[test]
    fn an_empty_wrapping_or_too_high_range_is_refused() {
        let area = DeviceArea::new();
        assert_eq!(
            plan_of(&area, 0xFEE0_0000, 0),
            Err(DeviceError::Empty(0xFEE0_0000))
        );
        // Not on a page: rounded out, it would be a page, but it is empty.
        assert_eq!(
            plan_of(&area, 0xFEE0_0010, 0),
            Err(DeviceError::Empty(0xFEE0_0010))
        );
        assert_eq!(
            plan_of(&area, u64::MAX - 7, 16),
            Err(DeviceError::Wraps(u64::MAX - 7))
        );
        // Its end fits, but rounding it up to a page does not.
        assert_eq!(
            plan_of(&area, u64::MAX - 0xFFF, 0xFFF),
            Err(DeviceError::Wraps(u64::MAX - 0xFFF))
        );
        assert_eq!(
            plan_of(&area, (1 << 52) - 4096, 4097),
            Err(DeviceError::TooHigh((1 << 52) - 4096))
        );
        assert!(plan_of(&area, (1 << 52) - 4096, 4096).is_ok());
    }

    #[test]
    fn a_range_overlapping_covered_memory_is_refused() {
        let area = DeviceArea::new();
        // Inside usable memory; from reserved memory one byte into usable
        // memory; from inside usable memory to past its end.
        assert_eq!(
            plan_of(&area, 0x10_0000, 4096),
            Err(DeviceError::Covered(0x10_0000))
        );
        assert_eq!(
            plan_of(&area, 0xF76_C000, 0x1001),
            Err(DeviceError::Covered(0xF76_D000))
        );
        assert_eq!(
            plan_of(&area, 0xFFF_F000, 0x2000),
            Err(DeviceError::Covered(0xFFF_F000))
        );
        // Every covered kind refuses, every other one does not.
        for kind in [
            Kind::Usable,
            Kind::Kernel,
            Kind::BootServices,
            Kind::Loader,
            Kind::FirmwareRuntime,
            Kind::AcpiReclaimable,
            Kind::AcpiPreserved,
            Kind::Device,
            Kind::Persistent,
            Kind::Reserved,
        ] {
            let listed = [region(0x4000_0000, 1, kind)];
            let planned = plan(&area, listed.into_iter(), 0, 0x4000_0000, 4096);
            if kind.in_physical_map() {
                assert_eq!(planned, Err(DeviceError::Covered(0x4000_0000)), "{kind:?}");
            } else {
                assert!(planned.is_ok(), "{kind:?}");
            }
        }
    }

    #[test]
    fn a_range_in_a_block_the_map_maps_is_refused() {
        let area = DeviceArea::new();
        // QEMU's reserved memory at 0xF6ED000 is not covered, but its block
        // holds usable memory, so the map maps it.
        assert_eq!(
            plan_of(&area, 0xF6F_0000, 4096),
            Err(DeviceError::InMap(0xF6F_0000))
        );
        // Usable memory over the block at 0 and one page into the block at
        // 4 MiB: a range from the block at 2 MiB, which holds none, into
        // the block at 4 MiB is refused for sharing it, and for overlapping
        // once it reaches the usable page.
        let listed = [
            region(0, 512, Kind::Usable),
            region(0x40_1000, 1, Kind::Usable),
        ];
        assert_eq!(
            plan(&area, listed.into_iter(), 6 * MIB, 0x3F_F000, 0x1001),
            Err(DeviceError::InMap(0x40_0000))
        );
        assert_eq!(
            plan(&area, listed.into_iter(), 6 * MIB, 0x3F_F000, 0x2001),
            Err(DeviceError::Covered(0x40_1000))
        );
        // The same block, beyond the reach, is not mapped.
        assert!(plan(&area, listed.into_iter(), 4 * MIB, 0x3F_F000, 0x1001).is_ok());
        // The block from 2 MiB holds no covered memory.
        assert!(plan(&area, listed.into_iter(), 6 * MIB, 0x20_0000, 0x1F_F000).is_ok());
        // Covered memory starting exactly where the next block starts
        // leaves the block before it alone.
        let next_block = [region(0x40_0000, 1, Kind::Usable)];
        assert!(plan(&area, next_block.into_iter(), 6 * MIB, 0x3F_F000, 0x1000).is_ok());
    }

    #[test]
    fn a_range_that_does_not_fit_what_is_left_is_refused() {
        let mut area = DeviceArea::new();
        // All 512 GiB fit at once; one page more does not.
        let whole = plan_of(&area, 1 << 40, TOP_SPAN).unwrap();
        assert_eq!(whole.length, TOP_SPAN);
        assert_eq!(
            plan_of(&area, 1 << 40, TOP_SPAN + 1),
            Err(DeviceError::NoRoom((TOP_SPAN >> 12) + 1))
        );
        // With all but one page handed out, one page fits and two do not.
        area.next = DEVICE_END - 4096;
        assert!(plan_of(&area, 1 << 40, 4096).is_ok());
        assert_eq!(plan_of(&area, 1 << 40, 4097), Err(DeviceError::NoRoom(2)));
        let last = plan_of(&area, 1 << 40, 4096).unwrap();
        commit(&mut area, &last).unwrap();
        assert_eq!(area.next, DEVICE_END);
        assert_eq!(plan_of(&area, 2 << 40, 1), Err(DeviceError::NoRoom(1)));
    }

    #[test]
    fn a_range_mapped_before_is_not_mapped_again() {
        let mut area = DeviceArea::new();
        let lapic = plan_of(&area, 0xFEE0_0000, 4096).unwrap();
        commit(&mut area, &lapic).unwrap();
        assert_eq!(area.ranges(), 1);
        // The same page again, a byte of it, and ranges that run into it
        // from below and out of it upward: the first page they share.
        for (start, length, at) in [
            (0xFEE0_0000, 4096, 0xFEE0_0000),
            (0xFEE0_0FFF, 1, 0xFEE0_0000),
            (0xFED0_0000, 0x10_0001, 0xFEE0_0000),
            (0xFEE0_0800, 0x1000, 0xFEE0_0000),
        ] {
            assert_eq!(
                plan_of(&area, start, length),
                Err(DeviceError::Mapped(at)),
                "{start:#x} {length:#x}"
            );
        }
        // The pages just below and just above are free to map, and each
        // joins the record's one range.
        let below = plan_of(&area, 0xFEDF_F000, 4096).unwrap();
        commit(&mut area, &below).unwrap();
        let above = plan_of(&area, 0xFEE0_1000, 1).unwrap();
        commit(&mut area, &above).unwrap();
        assert_eq!(area.ranges(), 1);
        assert_eq!(
            plan_of(&area, 0xFEDF_F000, 3 * 4096),
            Err(DeviceError::Mapped(0xFEDF_F000))
        );
        // A refusal for overlapping comes after the map's own: memory the
        // map covers is reported as such.
        assert_eq!(
            plan_of(&area, 0x10_0000, 4096),
            Err(DeviceError::Covered(0x10_0000))
        );
    }

    #[test]
    fn a_frame_buffer_over_a_device_mapped_before_is_refused() {
        // QEMU's machine, in the order the kernel maps: the local and I/O
        // interrupt controllers, the HPET and bus 0 of the configuration
        // space, then a frame buffer whose stated range covers the I/O
        // interrupt controller.
        let mut area = DeviceArea::new();
        for (start, length) in [
            (0xFEE0_0000, 4096),
            (0xFEC0_0000, 0x20),
            (0xFED0_0000, 0x400),
            (0xE000_0000, 1 << 20),
        ] {
            let planned = plan_of(&area, start, length).unwrap();
            commit(&mut area, &planned).unwrap();
        }
        assert_eq!(area.ranges(), 4);
        assert_eq!(
            plan_of(&area, 0xFEB0_0000, 4 << 20),
            Err(DeviceError::Mapped(0xFEC0_0000))
        );
        // Over the configuration space's bus 0, from below it.
        assert_eq!(
            plan_of(&area, 0xDFF0_0000, 2 << 20),
            Err(DeviceError::Mapped(0xE000_0000))
        );
        // QEMU's own, at 2 GiB, touches none of them.
        assert!(plan_of(&area, 0x8000_0000, 4_096_000).is_ok());
    }

    #[test]
    fn a_full_record_refuses_a_range_it_cannot_join() {
        let mut area = DeviceArea::new();
        // Every other bus of a segment's configuration space: none joins
        // the one before, so each takes an entry.
        for bus in 0..MAPPINGS as u64 {
            let planned = plan_of(&area, 0xE000_0000 + bus * (2 << 20), 1 << 20).unwrap();
            commit(&mut area, &planned).unwrap();
        }
        assert_eq!(area.ranges(), MAPPINGS);
        let next = 0xE000_0000 + MAPPINGS as u64 * (2 << 20);
        assert_eq!(
            plan_of(&area, next, 1 << 20),
            Err(DeviceError::RecordFull(MAPPINGS as u64))
        );
        // 32 entries, as `docs/kernel.md` says.
        assert_eq!(
            device_error_line(DeviceError::RecordFull(MAPPINGS as u64)).as_str(),
            "BISMUTH KERNEL DEVICE ERROR: the record of device mappings is full, ranges: 32"
        );
        // A bus between two recorded ones joins both, and one just past
        // the last joins it: neither needs an entry.
        let between = plan_of(&area, 0xE010_0000, 1 << 20).unwrap();
        commit(&mut area, &between).unwrap();
        assert_eq!(area.ranges(), MAPPINGS - 1);
        let after = plan_of(&area, next - (1 << 20), 1 << 20).unwrap();
        commit(&mut area, &after).unwrap();
        assert_eq!(area.ranges(), MAPPINGS - 1);
        // Now there is an entry free again.
        assert!(plan_of(&area, next + (1 << 20), 1 << 20).is_ok());
    }

    #[test]
    fn a_plan_made_before_another_was_committed_is_refused() {
        let mut area = DeviceArea::new();
        let first = plan_of(&area, 0xFEE0_0000, 4096).unwrap();
        let same = plan_of(&area, 0xFEE0_0000, 4096).unwrap();
        let other = plan_of(&area, 0xFEC0_0000, 4096).unwrap();
        let whole = plan_of(&area, 1 << 40, TOP_SPAN).unwrap();
        commit(&mut area, &first).unwrap();
        // `DeviceArea` is not `Clone`: what it holds, copied by field.
        let recorded = (area.next, area.mapped.clone());
        // Both starts are stale, even though the smaller plan still fits.
        for stale in [&other, &whole] {
            let error = commit(&mut area, stale).unwrap_err();
            assert_eq!(error, DeviceError::StalePlan);
            assert_eq!(
                device_error_line(error).as_str(),
                "BISMUTH KERNEL DEVICE ERROR: the device area has advanced since the mapping was planned"
            );
            assert_eq!((area.next, &area.mapped), (recorded.0, &recorded.1));
        }
        // Its pages were recorded since, though its addresses are free.
        let moved = Planned {
            virtual_start: area.next,
            address: area.next,
            ..same
        };
        assert_eq!(
            commit(&mut area, &moved),
            Err(DeviceError::Mapped(0xFEE0_0000))
        );
        // Longer than what is left, or wrapping: refused too.
        let long = Planned {
            length: DEVICE_END - area.next + 4096,
            ..moved
        };
        assert_eq!(
            commit(&mut area, &long),
            Err(DeviceError::NoRoom(long.length / 4096))
        );
        let wrapping = Planned {
            physical_start: u64::MAX - 0xFFF,
            ..moved
        };
        assert_eq!(
            commit(&mut area, &wrapping),
            Err(DeviceError::Wraps(u64::MAX - 0xFFF))
        );
        // None of them changed anything.
        assert_eq!((area.next, area.mapped), recorded);
    }

    #[test]
    fn ranges_join_their_neighbours_and_refuse_overlaps() {
        let mut ranges = Ranges::<3>::new();
        assert_eq!(ranges.add(0x10, 0x10), Err(Refusal::Empty));
        assert_eq!(ranges.add(0x10, 0x8), Err(Refusal::Empty));
        ranges.add(0x40, 0x50).unwrap();
        ranges.add(0x10, 0x20).unwrap();
        ranges.add(0x70, 0x80).unwrap();
        assert_eq!(ranges.used(), [(0x10, 0x20), (0x40, 0x50), (0x70, 0x80)]);
        // Full: a range touching none is refused, one touching one joins.
        assert_eq!(ranges.add(0x30, 0x38), Err(Refusal::Full));
        assert_eq!(ranges.check(0x30, 0x38), Err(Refusal::Full));
        ranges.add(0x50, 0x58).unwrap();
        ranges.add(0x68, 0x70).unwrap();
        ranges.add(0x8, 0x10).unwrap();
        assert_eq!(ranges.used(), [(0x8, 0x20), (0x40, 0x58), (0x68, 0x80)]);
        // Filling a gap joins both sides into one entry.
        ranges.add(0x58, 0x68).unwrap();
        assert_eq!(ranges.used(), [(0x8, 0x20), (0x40, 0x80)]);
        ranges.add(0x20, 0x40).unwrap();
        assert_eq!(ranges.used(), [(0x8, 0x80)]);
        assert_eq!(ranges.entries(), 1);
        // Overlaps, from inside, below, above and across: the first
        // address recorded.
        for (start, end, at) in [
            (0x10, 0x18, 0x10),
            (0x0, 0x9, 0x8),
            (0x7F, 0x90, 0x7F),
            (0x0, 0x100, 0x8),
        ] {
            assert_eq!(
                ranges.add(start, end),
                Err(Refusal::Overlap(at)),
                "{start:#x}"
            );
            assert_eq!(ranges.overlap(start, end), Some(at), "{start:#x}");
        }
        assert_eq!(ranges.overlap(0x80, 0x90), None);
        assert_eq!(ranges.overlap(0x0, 0x8), None);
        assert!(ranges.holds(0x8) && ranges.holds(0x7F));
        assert!(!ranges.holds(0x7) && !ranges.holds(0x80));
        // Refusals changed nothing.
        assert_eq!(ranges.used(), [(0x8, 0x80)]);
        // New entries go in address order, wherever they fall.
        ranges.add(0x200, 0x210).unwrap();
        ranges.add(0x100, 0x110).unwrap();
        assert_eq!(ranges.used(), [(0x8, 0x80), (0x100, 0x110), (0x200, 0x210)]);
        assert_eq!(ranges.check(0x110, 0x200), Ok(()));
        ranges.add(0x110, 0x200).unwrap();
        assert_eq!(ranges.used(), [(0x8, 0x80), (0x100, 0x210)]);
    }

    #[test]
    fn a_device_page_must_be_uncached_writable_and_not_executable() {
        let planned = Planned {
            virtual_start: DEVICE_BASE,
            physical_start: 0xFEE0_0000,
            length: 8192,
            address: DEVICE_BASE,
        };
        let good = Some((0xFEE0_1000, RW, Some(Caching::Uncached)));
        assert_eq!(check_mapped(&planned, 4096, good), Ok(()));
        let at = DEVICE_BASE + 4096;
        for found in [
            None,
            Some((0xFEE0_0000, RW, Some(Caching::Uncached))),
            Some((0xFEE0_1000, RW, Some(Caching::WriteBack))),
            Some((0xFEE0_1000, RW, None)),
            Some((0xFEE0_1000, RX, Some(Caching::Uncached))),
            Some((
                0xFEE0_1000,
                Permissions {
                    write: true,
                    execute: true,
                },
                Some(Caching::Uncached),
            )),
        ] {
            assert_eq!(
                check_mapped(&planned, 4096, found),
                Err(DeviceError::NotAsMapped(at)),
                "{found:?}"
            );
        }
    }

    #[test]
    fn a_register_read_lies_aligned_inside_the_bytes_asked_for() {
        let at = |address: u64, length: u64, offset: u64| register_at(address, length, offset);
        // An aligned start, a mapping asked for 0x400 bytes of its page:
        // the first word, the one at 0x30, the last whole word, one past
        // it, the page's last word, past the bytes asked for though inside
        // the page mapped, and an offset that is not a multiple of 4.
        assert_eq!(at(DEVICE_BASE, 0x400, 0), Ok(DEVICE_BASE));
        assert_eq!(at(DEVICE_BASE, 0x400, 0x30), Ok(DEVICE_BASE + 0x30));
        assert_eq!(at(DEVICE_BASE, 0x400, 0x3FC), Ok(DEVICE_BASE + 0x3FC));
        assert_eq!(
            at(DEVICE_BASE, 0x400, 0x400),
            Err(DeviceError::Register(0x400))
        );
        assert_eq!(
            at(DEVICE_BASE, 0x400, 0xFFC),
            Err(DeviceError::Register(0xFFC))
        );
        assert_eq!(
            at(DEVICE_BASE, 0x400, 2),
            Err(DeviceError::Unaligned(DEVICE_BASE + 2))
        );
        // An unaligned start, as `device::map(.., 0xFED0_0FFE, 4)` gives:
        // offset 0 is refused; on a longer range an offset that is not a
        // multiple of 4 is the aligned one, and one that is is not.
        let odd = DEVICE_BASE + 0xFFE;
        assert_eq!(at(odd, 4, 0), Err(DeviceError::Unaligned(odd)));
        assert_eq!(at(odd, 8, 2), Ok(DEVICE_BASE + 0x1000));
        assert_eq!(at(odd, 8, 4), Err(DeviceError::Unaligned(odd + 4)));
        assert_eq!(at(odd, 8, 6), Err(DeviceError::Register(6)));
        // A length that is not a multiple of 4 holds only its whole words;
        // one shorter than 4 holds none.
        assert_eq!(at(DEVICE_BASE, 6, 0), Ok(DEVICE_BASE));
        assert_eq!(at(DEVICE_BASE, 6, 4), Err(DeviceError::Register(4)));
        assert_eq!(at(DEVICE_BASE, 3, 0), Err(DeviceError::Register(0)));
        assert_eq!(at(DEVICE_BASE, 0, 0), Err(DeviceError::Register(0)));
        // Overflow: of the offset plus four, and of the address plus the
        // offset, refused, not wrapped.
        assert_eq!(
            at(DEVICE_BASE, u64::MAX, u64::MAX - 3),
            Err(DeviceError::Register(u64::MAX - 3))
        );
        assert_eq!(at(u64::MAX - 3, 16, 8), Err(DeviceError::Register(8)));
    }

    #[test]
    fn the_page_attribute_table_must_make_entry_3_uncached() {
        // The value the processor starts with: WB, WT, UC-, UC, twice.
        let reset = 0x0007_0406_0007_0406;
        assert_eq!(pat_type(reset, 0), 6);
        assert_eq!(pat_type(reset, 1), 4);
        assert_eq!(pat_type(reset, 2), 7);
        assert_eq!(pat_type(reset, 3), UNCACHED);
        assert_eq!(pat_type(reset, 7), UNCACHED);
        assert_eq!(check_pat(reset), Ok(()));
        // Entry 3 made write-combining (1) or write-back; reserved bits of
        // the byte do not count.
        for pat in [0x0107_0406_0107_0406, 0x0607_0406_0607_0406] {
            assert_eq!(check_pat(pat), Err(DeviceError::Pat(pat)), "{pat:#x}");
        }
        assert_eq!(check_pat(0xF807_0406), Ok(()));
    }

    #[test]
    fn the_lines_say_what_happened() {
        let switched = Switched {
            root: 0x10_5000,
            dropped: 2,
            checked: POINTS as u64,
            frames: 1,
        };
        assert_eq!(
            switch_line(&switched).as_str(),
            "BISMUTH KERNEL ADDRESS SPACE root=0x105000 dropped=2 checked=35 frames=1"
        );
        assert_eq!(
            switch_error_line(SpaceError::Unkept(300)).as_str(),
            "BISMUTH KERNEL ADDRESS SPACE ERROR: the boot stage's top-level table has an entry \
             in the kernel's half besides 256 and 511: 300"
        );
        assert_eq!(
            device_error_line(DeviceError::Unaligned(DEVICE_BASE + 0xFFE)).as_str(),
            "BISMUTH KERNEL DEVICE ERROR: the register is not 4-byte aligned at \
             0xffff808000000ffe"
        );
        let report = DeviceReport {
            physical: 0xFEE0_0000,
            address: DEVICE_BASE,
            register: 0x0005_0014,
            pat: 0x0007_0406_0007_0406,
            frames: 3,
            in_use: 9,
        };
        assert_eq!(
            device_line(&report).as_str(),
            "BISMUTH KERNEL DEVICE lapic=0xfee00000 at=0xffff808000000000 register=0x50014 \
             version=0x14 entries=6 pat=0x7040600070406 frames=3 in-use=9"
        );
        assert_eq!(
            switch_error_line(SpaceError::LowerHalf(3)).as_str(),
            "BISMUTH KERNEL ADDRESS SPACE ERROR: a lower-half top-level entry is not empty: 3"
        );
        assert_eq!(
            device_error_line(DeviceError::Covered(0x10_0000)).as_str(),
            "BISMUTH KERNEL DEVICE ERROR: the range overlaps memory the map covers at 0x100000"
        );
        assert_eq!(
            device_error_line(DeviceError::NoRoom(2)).as_str(),
            "BISMUTH KERNEL DEVICE ERROR: the range does not fit what is left of the device \
             area, pages: 2"
        );
        assert_eq!(
            device_error_line(DeviceError::NoFrame).as_str(),
            "BISMUTH KERNEL DEVICE ERROR: no free frame for a table"
        );
        assert_eq!(
            device_error_line(DeviceError::Mapped(0xFEC0_0000)).as_str(),
            "BISMUTH KERNEL DEVICE ERROR: the range overlaps a device mapped before at 0xfec00000"
        );
        assert_eq!(
            device_error_line(DeviceError::RecordFull(32)).as_str(),
            "BISMUTH KERNEL DEVICE ERROR: the record of device mappings is full, ranges: 32"
        );
        assert_eq!(
            device_error_line(DeviceError::TablesFull(16)).as_str(),
            "BISMUTH KERNEL DEVICE ERROR: the record of the kernel's table frames is full, runs: 16"
        );
        // Neither error line can be taken for the processor tables' line.
        assert!(
            !switch_error_line(SpaceError::NoFrame)
                .as_str()
                .starts_with("BISMUTH KERNEL TABLES")
        );
    }

    #[test]
    fn every_reason_reads_differently() {
        let space = [
            SpaceError::MapElsewhere(0),
            SpaceError::NotKept(0),
            SpaceError::Unkept(0),
            SpaceError::Before(0),
            SpaceError::Outside(0),
            SpaceError::NoFrame,
            SpaceError::TablesFull(0),
            SpaceError::NotLent(0),
            SpaceError::NotInCr3(0),
            SpaceError::Changed(0),
            SpaceError::LowerHalf(0),
            SpaceError::Entry(0),
            SpaceError::OutsideMap(0),
        ];
        let mut texts: Vec<_> = space.map(|error| reason(error).0).to_vec();
        texts.sort();
        texts.dedup();
        assert_eq!(texts.len(), space.len());
        let device = [
            DeviceError::Empty(0),
            DeviceError::Wraps(0),
            DeviceError::TooHigh(0),
            DeviceError::Covered(0),
            DeviceError::InMap(0),
            DeviceError::Mapped(0),
            DeviceError::RecordFull(0),
            DeviceError::StalePlan,
            DeviceError::NoRoom(0),
            DeviceError::TablesFull(0),
            DeviceError::NoFrame,
            DeviceError::NotLent(0),
            DeviceError::Refused(0),
            DeviceError::NotAsMapped(0),
            DeviceError::Pat(0),
            DeviceError::Register(0),
            DeviceError::Unaligned(0),
        ];
        let mut texts: Vec<_> = device.map(|error| device_reason(error).0).to_vec();
        texts.sort();
        texts.dedup();
        assert_eq!(texts.len(), device.len());
    }
}
