//! What the kernel reads of the ACPI tables, and what it prints of them:
//! from the root pointer the hand-off names, the table of tables (the XSDT
//! when the root pointer has one, else the RSDT), then the interrupt
//! controller table (MADT) it lists, which the kernel needs, and the HPET
//! table and the MCFG, which it can do without; a listed table it cannot
//! read is passed over with a line of its own. Every byte of the tables is
//! parsed by the `bismuth-acpi` library; this file decides which bytes may
//! be read, in what order, and what the lines say (`docs/kernel.md`, "The
//! ACPI tables").
//!
//! Nothing here touches memory. The tables are read through [`Memory`],
//! which the kernel implements over the map of physical memory and the
//! tests over a copy of QEMU's tables. Every range is held to the hand-off's
//! regions by [`allowed`] before it is read: only memory the hand-off lists
//! as ACPI reclaimable or ACPI preserved, wholly, inside the map's reach.
//! Such memory is covered by the map, so every 2 MiB block that holds it is
//! mapped; a range that strays out of it is refused with what it strayed
//! into, so that no read can fault on a block the map leaves out.
//!
//! This file has no hardware code, so `xtask` also compiles it on the
//! development machine (with `#[path]`) and runs the tests at the bottom.

use bismuth_acpi::{Entry, Error as TableError, Header, Madt, Root, Rsdp, TableList};
use bismuth_handoff::{Handoff, Kind};

/// The size of the map's pages: a block of this size inside the reach is
/// mapped if any region of a kind the map covers touches it.
const BLOCK: u64 = 0x20_0000;
/// The header every table starts with (ACPI 6.5, section 5.2.6).
const HEADER_SIZE: u64 = 36;
/// The MADT's signature (section 5.2.12).
const MADT_SIGNATURE: [u8; 4] = *b"APIC";
/// From this MADT revision on, a processor's "online capable" flag means
/// it can be brought online while the system runs (section 5.2.12.2,
/// "Local APIC Flags"); below it the bit is reserved.
const ONLINE_CAPABLE_REVISION: u8 = 5;

/// The structure an error names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Name {
    /// The root pointer the hand-off names.
    RootPointer,
    /// The table of tables with 32-bit entries.
    Rsdt,
    /// The table of tables with 64-bit entries.
    Xsdt,
    /// A table the table of tables lists, while its header is read to learn
    /// what it is.
    Listed,
    /// The interrupt controller table.
    Madt,
    /// The HPET's table (IA-PC HPET Specification 1.0a, section 3.2.4).
    Hpet,
    /// The table of PCI Express configuration space (PCI Firmware
    /// Specification, "MCFG Table Description").
    Mcfg,
}

impl Name {
    /// How a line names it.
    pub fn text(self) -> &'static str {
        match self {
            Name::RootPointer => "root pointer",
            Name::Rsdt => "RSDT",
            Name::Xsdt => "XSDT",
            Name::Listed => "table",
            Name::Madt => "MADT",
            Name::Hpet => "HPET table",
            Name::Mcfg => "MCFG",
        }
    }
}

/// Why a range of physical memory may not be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// It is empty, or reaches past the map's reach.
    OutsideReach,
    /// Part of it is in a 2 MiB block that holds no memory the map covers,
    /// which the map leaves out: reading it would fault.
    LeftOut,
    /// Part of it is in memory the map does not cover (a device's,
    /// persistent, reserved or not listed at all) in a block that is mapped
    /// for the covered memory it also holds: mapped, but not to be touched.
    Uncovered,
    /// Part of it is in memory the map covers that is not ACPI memory.
    NotAcpi,
}

/// What went wrong.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AcpiError {
    /// The hand-off names no root pointer: the firmware gave none, or the
    /// structure is older than version 1.2.
    NoRoot,
    /// The structure `name` at `at` may not be read.
    Refused {
        /// What it is.
        name: Name,
        /// Its physical address.
        at: u64,
        /// Why.
        refusal: Refusal,
    },
    /// The reader refused the structure `name` at `at`.
    Table {
        /// What it is.
        name: Name,
        /// Its physical address.
        at: u64,
        /// What the reader returned.
        error: TableError,
    },
    /// The table of tables `name` at `at` lists no MADT whose header could
    /// be read.
    NoMadt {
        /// Which table of tables.
        name: Name,
        /// Its physical address.
        at: u64,
        /// How many listed tables were skipped: one of them may have been
        /// the MADT.
        skipped: u64,
    },
}

/// A listed table the reading passed over, because it could not be read
/// and the kernel does without it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Skip {
    /// Its place in the table of tables, from 0.
    pub entry: u64,
    /// Why, naming it and its address.
    pub error: AcpiError,
}

/// Whether the `length` bytes from physical address `at` may be read: all
/// inside `reach`, and all in regions `handoff` lists as ACPI reclaimable
/// or ACPI preserved, which may be several neighbouring ones. The reach is
/// checked first: a range that ends past it is refused as past the reach
/// whatever its earlier bytes lie in. Otherwise the refusal says what the
/// first byte that is not in such a region lies in. The regions are
/// sorted and do not overlap, as the reader guarantees.
pub fn allowed(handoff: &Handoff, reach: u64, at: u64, length: u64) -> Result<(), Refusal> {
    let end = at
        .checked_add(length)
        .filter(|end| length > 0 && *end <= reach)
        .ok_or(Refusal::OutsideReach)?;
    // The first byte not yet found in ACPI memory.
    let mut next = at;
    for region in handoff.regions() {
        if region.end() <= next {
            continue;
        }
        if region.start > next {
            break;
        }
        if !matches!(region.kind, Kind::AcpiReclaimable | Kind::AcpiPreserved) {
            return Err(stray(handoff, next, Some(region.kind)));
        }
        next = region.end();
        if next >= end {
            return Ok(());
        }
    }
    Err(stray(handoff, next, None))
}

/// What the byte at `at` lies in, if not ACPI memory: a region of `kind`,
/// or none.
fn stray(handoff: &Handoff, at: u64, kind: Option<Kind>) -> Refusal {
    let block = at & !(BLOCK - 1);
    let block_end = block.saturating_add(BLOCK);
    let mapped = handoff
        .regions()
        .any(|r| r.kind.in_physical_map() && r.start < block_end && block < r.end());
    if !mapped {
        Refusal::LeftOut
    } else if kind.is_some_and(Kind::in_physical_map) {
        Refusal::NotAcpi
    } else {
        Refusal::Uncovered
    }
}

/// Where the tables' bytes come from.
pub trait Memory {
    /// The `length` bytes from physical address `at`, exactly, or why they
    /// may not be read. An implementation that reads memory must refuse
    /// what [`allowed`] refuses.
    fn bytes(&self, at: u64, length: u64) -> Result<&[u8], Refusal>;
}

/// What the kernel reports of the MADT.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Summary {
    /// Processors whose local interrupt controller is enabled.
    pub processors: u64,
    /// Processors not enabled now that can be brought online, as a table of
    /// revision 5 or later says; 0 for an older table, which cannot say.
    pub more: u64,
    /// The physical address of the local interrupt controllers: the
    /// address override's if there is one, else the table's 32-bit field.
    pub local: u64,
    /// How many I/O interrupt controllers.
    pub io: u64,
    /// The physical address of the first, in table order.
    pub first_io: Option<u32>,
    /// How many interrupt source overrides.
    pub overrides: u64,
    /// Whether the two legacy 8259 controllers are present.
    pub legacy: bool,
    /// How many local x2APIC NMI entries (type 10) the MADT has.
    pub x2nmis: u64,
    /// How many tables the table of tables lists.
    pub listed: u64,
    /// How many of them were read: their header, and the whole of those the
    /// kernel keeps.
    pub read: u64,
    /// How many were skipped because they could not be read.
    pub skipped: u64,
}

/// The x2APIC IDs, from 0, that the processor count checks for an ID listed
/// twice: 32,768, one bit each on the stack, 4 KiB. An x2APIC entry with a
/// larger ID is counted without that check.
pub const X2APIC_IDS_CHECKED: u32 = 1 << 15;

/// A set of numbers below `64 * N`, one bit each. A number past the end is
/// never in it and cannot be added.
struct Bits<const N: usize>([u64; N]);

impl<const N: usize> Bits<N> {
    fn new() -> Self {
        Bits([0; N])
    }

    /// The word and the bit `number` is in; the word may be past the end.
    fn place(number: u32) -> (usize, u64) {
        // A u32 always fits in a usize on the targets Bismuth builds for.
        let word = usize::try_from(number / 64).unwrap_or(usize::MAX);
        (word, 1 << (number % 64))
    }

    fn contains(&self, number: u32) -> bool {
        let (word, bit) = Self::place(number);
        self.0.get(word).is_some_and(|w| w & bit != 0)
    }

    /// Adds `number`; whether it was new. A number past the end counts as
    /// new every time.
    fn insert(&mut self, number: u32) -> bool {
        let (word, bit) = Self::place(number);
        match self.0.get_mut(word) {
            Some(w) if *w & bit != 0 => false,
            Some(w) => {
                *w |= bit;
                true
            }
            None => true,
        }
    }
}

/// Counts what `madt` lists. A processor is a local APIC entry, or an
/// x2APIC entry whose ID no local APIC entry has (section 5.2.12.12: IDs
/// from 255 up need the x2APIC form, and firmware may list a processor in
/// both); a disabled one counts as one more only if the table is revision
/// 5 or later and it is online capable. A local APIC ID is one processor's
/// (section 5.2.12.2: each processor has its own), so an ID listed again in
/// the same form is the same processor and is not counted again: the first
/// entry for it decides. That check is exact for local APIC IDs, which are
/// 8 bits, and for x2APIC IDs below [`X2APIC_IDS_CHECKED`]. Two passes over
/// the entries, so the time grows with their number, not its square.
pub fn summarize(madt: &Madt) -> Summary {
    let revision = madt.table().revision();
    let mut summary = Summary {
        processors: 0,
        more: 0,
        local: u64::from(madt.local_apic_address()),
        io: 0,
        first_io: None,
        overrides: 0,
        legacy: madt.has_legacy_pics(),
        x2nmis: 0,
        listed: 0,
        read: 0,
        skipped: 0,
    };
    // The IDs the local APIC entries list, whatever their flags.
    let mut local_ids = Bits::<4>::new();
    for entry in madt.entries() {
        if let Entry::LocalApic { apic_id, .. } = entry {
            local_ids.insert(u32::from(apic_id));
        }
    }
    let mut counted_local = Bits::<4>::new();
    let mut counted_x2 = Bits::<{ X2APIC_IDS_CHECKED as usize / 64 }>::new();
    let mut overridden = false;
    let count = |summary: &mut Summary, flags: bismuth_acpi::ProcessorFlags| {
        if flags.enabled {
            summary.processors = summary.processors.saturating_add(1);
        } else if flags.online_capable && revision >= ONLINE_CAPABLE_REVISION {
            summary.more = summary.more.saturating_add(1);
        }
    };
    for entry in madt.entries() {
        match entry {
            Entry::LocalApic { apic_id, flags, .. } => {
                if counted_local.insert(u32::from(apic_id)) {
                    count(&mut summary, flags);
                }
            }
            Entry::LocalX2Apic {
                x2apic_id, flags, ..
            } => {
                if !local_ids.contains(x2apic_id) && counted_x2.insert(x2apic_id) {
                    count(&mut summary, flags);
                }
            }
            Entry::LocalX2ApicNmi { .. } => {
                summary.x2nmis = summary.x2nmis.saturating_add(1);
            }
            Entry::IoApic { address, .. } => {
                summary.io = summary.io.saturating_add(1);
                summary.first_io.get_or_insert(address);
            }
            Entry::InterruptOverride { .. } => {
                summary.overrides = summary.overrides.saturating_add(1);
            }
            // Section 5.2.12.8: at most one; the first is used.
            Entry::LocalApicAddress { address } if !overridden => {
                summary.local = address;
                overridden = true;
            }
            _ => {}
        }
    }
    summary
}

/// As [`read_tables`], with only the summary kept and the skipped tables
/// collected, for the tests.
#[cfg(test)]
pub fn read<M: Memory>(handoff: &Handoff, memory: &M) -> Result<Summary, AcpiError> {
    read_tables(handoff, memory, &mut |_| {}).map(|tables| tables.summary)
}

/// The HPET table's signature (IA-PC HPET Specification 1.0a, section
/// 3.2.4).
const HPET_SIGNATURE: [u8; 4] = *b"HPET";
/// The MCFG's signature (PCI Firmware Specification, "MCFG Table
/// Description").
const MCFG_SIGNATURE: [u8; 4] = *b"MCFG";

/// What the kernel keeps of the ACPI tables: the MADT's summary with the
/// reading's counts, the MADT itself, and the HPET table's and the MCFG's
/// addresses and bytes if they are listed and could be read.
#[derive(Debug, Clone, Copy)]
pub struct Tables<'a> {
    /// What [`summarize`] counts, and how many tables were listed, read and
    /// skipped.
    pub summary: Summary,
    /// The MADT, checked.
    pub madt: Madt<'a>,
    /// The first HPET table listed that could be read, its physical address
    /// and its bytes, exactly its stated length; the `bismuth-timers`
    /// library checks and reads it.
    pub hpet: Option<(u64, &'a [u8])>,
    /// The first MCFG listed that could be read, the same way; the
    /// `bismuth-pci` library checks and reads it.
    pub mcfg: Option<(u64, &'a [u8])>,
}

/// Reads the root pointer `handoff` names, the table of tables it names,
/// and the header of every table that lists, in order, through `memory`;
/// the first MADT, the first HPET table and the first MCFG are read whole.
/// Each table is read in two steps: its header, whose length says how many
/// bytes the whole table takes, then exactly that many; the root pointer in
/// up to three, as [`Rsdp::length`] asks. The MADT is checked by the
/// reader and counted ([`summarize`]); the other two are only kept, for
/// their own readers.
///
/// The kernel needs the root pointer, the table of tables and the MADT: any
/// of them that may not be read or is malformed is the error returned, and
/// so is a list with no MADT. Any other listed table that may not be read
/// (a header outside ACPI memory or stating a length shorter than a header,
/// an HPET table or MCFG whose stated length runs out of ACPI memory) is
/// handed to `skipped` and passed over: the kernel does without it. An
/// unreadable header may hide a MADT too; it is passed over the same way,
/// and the first MADT listed after it whose header can be read is the one
/// read. Only when no listed MADT has a header that can be read is the
/// error [`AcpiError::NoMadt`], with the count of tables skipped. The bodies
/// of the tables not kept are not read, so their checksums are not checked.
pub fn read_tables<'m, M: Memory>(
    handoff: &Handoff,
    memory: &'m M,
    skipped: &mut impl FnMut(Skip),
) -> Result<Tables<'m>, AcpiError> {
    let (name, list_at, list) = table_list(handoff, memory)?;
    let mut madt = None;
    let mut hpet = None;
    let mut mcfg = None;
    let (mut listed, mut read, mut skips) = (0u64, 0u64, 0u64);
    for address in list.addresses() {
        let entry = listed;
        listed = listed.saturating_add(1);
        let mut skip = |error: AcpiError| {
            skips = skips.saturating_add(1);
            skipped(Skip { entry, error });
        };
        let signature = match header(memory, Name::Listed, address) {
            Ok(header) => header.signature,
            Err(error) => {
                skip(error);
                continue;
            }
        };
        if signature == MADT_SIGNATURE && madt.is_none() {
            let whole = Madt::read(table(memory, Name::Madt, address)?)
                .map_err(|error| table_error(Name::Madt, address, error))?;
            madt = Some(whole);
        } else if let Some((slot, name)) = match signature {
            HPET_SIGNATURE if hpet.is_none() => Some((&mut hpet, Name::Hpet)),
            MCFG_SIGNATURE if mcfg.is_none() => Some((&mut mcfg, Name::Mcfg)),
            _ => None,
        } {
            match table(memory, name, address) {
                Ok(bytes) => *slot = Some((address, bytes)),
                Err(error) => {
                    skip(error);
                    continue;
                }
            }
        }
        read = read.saturating_add(1);
    }
    let madt = madt.ok_or(AcpiError::NoMadt {
        name,
        at: list_at,
        skipped: skips,
    })?;
    let mut summary = summarize(&madt);
    (summary.listed, summary.read, summary.skipped) = (listed, read, skips);
    Ok(Tables {
        summary,
        madt,
        hpet,
        mcfg,
    })
}

/// The table of tables the root pointer `handoff` names leads to: which
/// one, its physical address, and the table read and checked.
fn table_list<'m, M: Memory>(
    handoff: &Handoff,
    memory: &'m M,
) -> Result<(Name, u64, TableList<'m>), AcpiError> {
    let at = handoff.acpi_root().ok_or(AcpiError::NoRoot)?;
    let rsdp = root_pointer(memory, at)?;
    let (name, list_at) = match rsdp.root() {
        Root::Rsdt(address) => (Name::Rsdt, u64::from(address)),
        Root::Xsdt(address) => (Name::Xsdt, address),
    };
    let list = TableList::read(table(memory, name, list_at)?)
        .map_err(|error| table_error(name, list_at, error))?;
    // The reader takes either signature; the root pointer said which.
    if list.is_extended() != (name == Name::Xsdt) {
        return Err(table_error(name, list_at, TableError::BadSignature));
    }
    Ok((name, list_at, list))
}

/// The root pointer at `at`: 20 bytes, then as many as [`Rsdp::length`]
/// says, until it says no more are needed; then exactly those bytes go to
/// [`Rsdp::read`].
fn root_pointer<M: Memory>(memory: &M, at: u64) -> Result<Rsdp, AcpiError> {
    let name = Name::RootPointer;
    let mut bytes: &[u8] = &[];
    // 20 bytes, then 36 for revision 2, then a longer stated length: the
    // fourth pass always has what it needs.
    for _ in 0..4 {
        let wanted = Rsdp::length(bytes).map_err(|error| table_error(name, at, error))?;
        if wanted <= bytes.len() {
            return Rsdp::read(bytes).map_err(|error| table_error(name, at, error));
        }
        bytes = read_bytes(memory, name, at, wanted as u64)?;
    }
    Err(table_error(name, at, TableError::Truncated))
}

/// The header of the table `name` at `at`.
fn header<M: Memory>(memory: &M, name: Name, at: u64) -> Result<Header, AcpiError> {
    Header::read(read_bytes(memory, name, at, HEADER_SIZE)?)
        .map_err(|error| table_error(name, at, error))
}

/// The whole table `name` at `at`, exactly its stated length.
fn table<M: Memory>(memory: &M, name: Name, at: u64) -> Result<&[u8], AcpiError> {
    let length = header(memory, name, at)?.length;
    read_bytes(memory, name, at, length as u64)
}

fn read_bytes<M: Memory>(memory: &M, name: Name, at: u64, length: u64) -> Result<&[u8], AcpiError> {
    memory
        .bytes(at, length)
        .map_err(|refusal| AcpiError::Refused { name, at, refusal })
}

fn table_error(name: Name, at: u64, error: TableError) -> AcpiError {
    AcpiError::Table { name, at, error }
}

/// A line of text built without allocation, cut short rather than
/// overflow.
pub struct Line {
    bytes: [u8; Line::CAPACITY],
    length: usize,
}

impl Line {
    /// The most bytes a line holds, more than the longest the kernel makes:
    /// a PCI function's line with six prefetchable memory registers of a
    /// reserved width takes 224, the most any line of the walk can
    /// (`kernel/src/pci.rs`, `the_longest_line_the_walk_makes_fits`).
    pub const CAPACITY: usize = 256;

    /// A line that starts with `start`.
    pub fn new(start: &str) -> Line {
        let mut line = Line {
            bytes: [0; Line::CAPACITY],
            length: 0,
        };
        line.push(start);
        line
    }

    /// Adds `text`, as much of it as fits.
    pub fn push(&mut self, text: &str) -> &mut Line {
        for &byte in text.as_bytes() {
            if let Some(slot) = self.bytes.get_mut(self.length) {
                *slot = byte;
                self.length += 1;
            }
        }
        self
    }

    /// Adds `value` in decimal.
    pub fn push_decimal(&mut self, value: u64) -> &mut Line {
        let mut digits = [0u8; 20];
        let mut at = digits.len();
        let mut rest = value;
        while let Some(slot) = at.checked_sub(1).and_then(|next| digits.get_mut(next)) {
            *slot = b'0' + (rest % 10) as u8;
            at -= 1;
            rest /= 10;
            if rest == 0 {
                break;
            }
        }
        self.push(core::str::from_utf8(digits.get(at..).unwrap_or_default()).unwrap_or("?"))
    }

    /// `0x` and the hexadecimal digits of `value`, lowercase, without
    /// leading zeros.
    pub fn push_hex(&mut self, value: u64) -> &mut Line {
        self.push("0x");
        let digits = (64 - value.leading_zeros()).div_ceil(4).max(1);
        for shift in (0..digits).rev() {
            let digit = (value >> (shift * 4)) as u8 & 0xF;
            let text = [if digit < 10 {
                b'0' + digit
            } else {
                b'a' + digit - 10
            }];
            self.push(core::str::from_utf8(&text).unwrap_or("?"));
        }
        self
    }

    /// The text so far.
    pub fn as_str(&self) -> &str {
        core::str::from_utf8(self.bytes.get(..self.length).unwrap_or_default()).unwrap_or("?")
    }
}

/// The line the kernel prints once it has read the MADT: `BISMUTH KERNEL
/// ACPI processors=<n> more=<n> lapic=<address> ioapics=<n>
/// ioapic=<address or none> overrides=<n> pic=<0 or 1> x2nmis=<n>
/// listed=<n> read=<n> skipped=<n>`.
pub fn summary_line(summary: &Summary) -> Line {
    let mut line = Line::new("BISMUTH KERNEL ACPI processors=");
    line.push_decimal(summary.processors)
        .push(" more=")
        .push_decimal(summary.more)
        .push(" lapic=")
        .push_hex(summary.local)
        .push(" ioapics=")
        .push_decimal(summary.io)
        .push(" ioapic=");
    match summary.first_io {
        Some(address) => line.push_hex(u64::from(address)),
        None => line.push("none"),
    };
    line.push(" overrides=")
        .push_decimal(summary.overrides)
        .push(" pic=")
        .push(if summary.legacy { "1" } else { "0" })
        .push(" x2nmis=")
        .push_decimal(summary.x2nmis)
        .push(" listed=")
        .push_decimal(summary.listed)
        .push(" read=")
        .push_decimal(summary.read)
        .push(" skipped=")
        .push_decimal(summary.skipped);
    line
}

/// How many skipped tables get a line of their own; the count of the rest
/// is one more line ([`more_skipped_line`]). A table of tables can list
/// hundreds of millions of tables, each of which may be unreadable.
pub const SKIPS_SHOWN: u64 = 8;

/// The line for a skipped table: `BISMUTH KERNEL ACPI SKIPPED entry <n>: `
/// and what went wrong, as an error line words it.
pub fn skip_line(skip: &Skip) -> Line {
    let mut line = Line::new("BISMUTH KERNEL ACPI SKIPPED entry ");
    line.push_decimal(skip.entry).push(": ");
    push_reason(&mut line, &skip.error);
    line
}

/// After `skipped` tables were skipped, the line that says how many had no
/// line of their own, `BISMUTH KERNEL ACPI SKIPPED <n> more`, if any.
pub fn more_skipped_line(skipped: u64) -> Option<Line> {
    let more = skipped.checked_sub(SKIPS_SHOWN).filter(|&more| more > 0)?;
    let mut line = Line::new("BISMUTH KERNEL ACPI SKIPPED ");
    line.push_decimal(more).push(" more");
    Some(line)
}

/// The line the kernel prints when it cannot read the tables:
/// `BISMUTH KERNEL ACPI ERROR: ` and what went wrong.
pub fn error_line(error: &AcpiError) -> Line {
    let mut line = Line::new("BISMUTH KERNEL ACPI ERROR: ");
    push_reason(&mut line, error);
    line
}

/// Adds what went wrong to `line`, as [`error_line`] words it after its
/// start.
pub fn push_reason(line: &mut Line, error: &AcpiError) {
    let (name, at) = match *error {
        AcpiError::NoRoot => {
            line.push("the hand-off gives no root pointer");
            return;
        }
        AcpiError::Refused { name, at, .. }
        | AcpiError::Table { name, at, .. }
        | AcpiError::NoMadt { name, at, .. } => (name, at),
    };
    line.push("the ")
        .push(name.text())
        .push(" at ")
        .push_hex(at)
        .push(" ");
    match *error {
        AcpiError::Refused { refusal, .. } => {
            line.push(match refusal {
                Refusal::OutsideReach => "reaches past the map of physical memory",
                Refusal::LeftOut => "is in a 2 MiB block the map leaves out",
                Refusal::Uncovered => "is in memory the map does not cover",
                Refusal::NotAcpi => "is not in ACPI memory",
            });
        }
        AcpiError::Table { error, .. } => {
            match error {
                TableError::Truncated => line.push("is cut short"),
                TableError::BadSignature => line.push("has the wrong signature"),
                TableError::BadChecksum => line.push("fails its checksum"),
                TableError::BadExtendedChecksum => line.push("fails its extended checksum"),
                TableError::LengthTooShort => line.push("states a length shorter than its fields"),
                TableError::LengthPastEnd => line.push("states a length past its bytes"),
                TableError::NoRootTable => line.push("names no table of tables"),
                TableError::PartialEntry => line.push("is not a whole number of entries"),
                TableError::EntryTooShort { offset } => line
                    .push("has an entry too short for its type at offset ")
                    .push_decimal(offset as u64),
                TableError::EntryPastEnd { offset } => line
                    .push("has an entry running past its end at offset ")
                    .push_decimal(offset as u64),
            };
        }
        AcpiError::NoMadt { skipped, .. } => {
            line.push("lists no MADT");
            if skipped > 0 {
                line.push(" it could read; tables skipped: ")
                    .push_decimal(skipped);
            }
        }
        AcpiError::NoRoot => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bismuth_handoff::{Builder, PhysicalMap, Region};

    // UEFI 2.10, section 7.2, `EFI_MEMORY_TYPE`.
    const RESERVED: u32 = 0;
    const BOOT_DATA: u32 = 4;
    const CONVENTIONAL: u32 = 7;
    const ACPI_RECLAIM: u32 = 9;
    const ACPI_NVS: u32 = 10;
    const MMIO: u32 = 11;

    const MIB: u64 = 1 << 20;
    /// Where the captured tables lie: the pages from the lowest table to the
    /// end of the root pointer's page (`acpi/tests/data/qemu-q35.md`).
    const IMAGE: u64 = 0x0F77_4000;
    const IMAGE_END: u64 = 0x0F77_F000;
    const ROOT: u64 = 0x0F77_E014;
    const RSDT: u64 = 0x0F77_D074;
    const XSDT: u64 = 0x0F77_D0E8;
    const MADT: u64 = 0x0F77_8000;

    /// A machine like QEMU's with 256 MiB, and more: usable memory with the
    /// legacy hole below 1 MiB not listed, an ACPI region across the 2 MiB
    /// boundary at 2 MiB, reserved memory inside a usable block, the
    /// tables' pages as ACPI reclaimable memory and a page of ACPI NVS
    /// after them, boot-services data to 256 MiB, then a gap, an ACPI
    /// region that ends on a 2 MiB boundary with no memory after it, a
    /// device's registers and reserved memory in blocks that hold nothing
    /// covered, and memory that ends at the map's reach of 1 GiB.
    fn regions() -> Vec<(u32, u64, u64)> {
        vec![
            (CONVENTIONAL, 0, 0xA_0000),
            (CONVENTIONAL, MIB, 0x1F_F000),
            (ACPI_RECLAIM, 0x1F_F000, 0x20_1000),
            (CONVENTIONAL, 0x20_1000, 0x0F6E_D000),
            (RESERVED, 0x0F6E_D000, 0x0F76_D000),
            (CONVENTIONAL, 0x0F76_D000, IMAGE),
            (ACPI_RECLAIM, IMAGE, IMAGE_END),
            (ACPI_NVS, IMAGE_END, 0x0F78_0000),
            (BOOT_DATA, 0x0F78_0000, 256 * MIB),
            (ACPI_RECLAIM, 0x1FE0_0000, 0x2000_0000),
            (MMIO, 0x2400_0000, 0x2400_1000),
            (RESERVED, 0x2800_0000, 0x2800_1000),
            (CONVENTIONAL, 0x3FE0_0000, 0x4000_0000),
        ]
    }

    const REACH: u64 = 1 << 30;

    /// The hand-off structure for [`regions`], with the ACPI root pointer
    /// `root`, or as version 1.1 with `None`.
    fn handoff_bytes(root: Option<u64>) -> Vec<u8> {
        let regions = regions();
        let mut space = vec![Region::default(); regions.len()];
        let mut builder = Builder::new(&mut space);
        for (kind, start, end) in regions {
            builder
                .add_firmware(kind, start, (end - start) / 4096)
                .expect("a descriptor");
        }
        builder
            .set_physical_map(PhysicalMap {
                base: 0xFFFF_8000_0000_0000,
                reach: REACH,
            })
            .expect("a map");
        if let Some(root) = root {
            builder.set_acpi_root(root).expect("a root pointer");
        }
        let mut out = vec![0; 4096];
        let length = builder.write(&mut out).expect("written");
        out.truncate(length);
        if root.is_none() {
            // Stated as version 1.1, whose header ends before the field.
            out[10] = 1;
        }
        out
    }

    fn check(at: u64, length: u64) -> Result<(), Refusal> {
        let bytes = handoff_bytes(Some(ROOT));
        let handoff = Handoff::read(&bytes).expect("readable");
        allowed(&handoff, REACH, at, length)
    }

    #[test]
    fn only_acpi_memory_inside_the_reach_may_be_read() {
        for (at, length) in [
            // The root pointer, which ends in 0x014, and every table.
            (ROOT, 36),
            (MADT, 120),
            (IMAGE, IMAGE_END - IMAGE),
            // Across a page and into the ACPI NVS page after the tables.
            (IMAGE_END - 8, 16),
            (IMAGE, 0x0F78_0000 - IMAGE),
            // Across the 2 MiB boundary inside one region.
            (0x1F_F800, 0x1000),
            // One byte, and a region's last byte.
            (0x0F77_5000, 1),
            (0x1FFF_FFFF, 1),
        ] {
            assert_eq!(check(at, length), Ok(()), "{at:#x} {length:#x}");
        }
    }

    #[test]
    fn every_way_out_of_acpi_memory_is_named() {
        for (at, length, refusal) in [
            // Past the reach, or wrapping, or empty.
            (REACH, 1, Refusal::OutsideReach),
            (REACH - 8, 16, Refusal::OutsideReach),
            (0x8000_0000, 36, Refusal::OutsideReach),
            (u64::MAX - 7, 16, Refusal::OutsideReach),
            (ROOT, 0, Refusal::OutsideReach),
            // A block that holds nothing covered: in a gap, on a device's
            // registers, on reserved memory.
            (0x1800_0000, 36, Refusal::LeftOut),
            (0x2400_0000, 36, Refusal::LeftOut),
            (0x2800_0000, 36, Refusal::LeftOut),
            // Running off the end of ACPI memory into such a block.
            (0x1FFF_F000, 0x2000, Refusal::LeftOut),
            // Unlisted bytes in a mapped block: the legacy hole.
            (0xA_0000, 20, Refusal::Uncovered),
            (0x9_FFF0, 0x20, Refusal::NotAcpi),
            // Reserved memory inside a block of usable memory.
            (0x0F6E_D000, 36, Refusal::Uncovered),
            // Memory the map covers that is not ACPI memory.
            (0x1000, 36, Refusal::NotAcpi),
            (0x0F78_0000, 36, Refusal::NotAcpi),
            (0x3FE0_0000, 36, Refusal::NotAcpi),
            // Running past the tables' memory into memory of another kind.
            (0x0F77_FFF0, 0x20, Refusal::NotAcpi),
            (0x20_0800, 0x1000, Refusal::NotAcpi),
            // Starting before it.
            (IMAGE - 8, 36, Refusal::NotAcpi),
        ] {
            assert_eq!(check(at, length), Err(refusal), "{at:#x} {length:#x}");
        }
    }

    /// QEMU's tables as `acpi/tests/data/qemu-q35.md` describes them, laid
    /// out at their addresses in a copy of the pages that hold them.
    fn tables() -> Vec<u8> {
        let mut image = vec![0; (IMAGE_END - IMAGE) as usize];
        let mut rest: &[u8] = include_bytes!("../../acpi/tests/data/qemu-q35.bin");
        while !rest.is_empty() {
            let address = u64::from_le_bytes(rest[..8].try_into().unwrap());
            let length = u32::from_le_bytes(rest[8..12].try_into().unwrap()) as usize;
            let at = (address - IMAGE) as usize;
            image[at..at + length].copy_from_slice(&rest[12..12 + length]);
            rest = &rest[12 + length..];
        }
        image
    }

    /// Memory that holds `image` at [`IMAGE`] and refuses what [`allowed`]
    /// refuses under `handoff`, as the kernel's does.
    struct Captured<'a> {
        handoff: Handoff<'a>,
        image: Vec<u8>,
    }

    impl Memory for Captured<'_> {
        fn bytes(&self, at: u64, length: u64) -> Result<&[u8], Refusal> {
            allowed(&self.handoff, REACH, at, length)?;
            // Only the tables' pages are copied; other ACPI memory reads as
            // a refusal the tests do not expect.
            let start = at.checked_sub(IMAGE).ok_or(Refusal::Uncovered)? as usize;
            self.image
                .get(start..start + length as usize)
                .ok_or(Refusal::Uncovered)
        }
    }

    fn read_with(root: Option<u64>, image: Vec<u8>) -> Result<Summary, AcpiError> {
        let bytes = handoff_bytes(root);
        let handoff = Handoff::read(&bytes).expect("readable");
        let memory = Captured { handoff, image };
        read(&memory.handoff, &memory)
    }

    /// What QEMU's MADT lists (`acpi/src/tests.rs` reads it entry by entry),
    /// and the six tables its XSDT lists, all read.
    const QEMU: Summary = Summary {
        processors: 1,
        more: 0,
        local: 0xFEE0_0000,
        io: 1,
        first_io: Some(0xFEC0_0000),
        overrides: 5,
        legacy: true,
        x2nmis: 0,
        listed: 6,
        read: 6,
        skipped: 0,
    };

    #[test]
    fn qemus_tables_give_its_line() {
        let summary = read_with(Some(ROOT), tables()).expect("read");
        assert_eq!(summary, QEMU);
        assert_eq!(
            summary_line(&summary).as_str(),
            "BISMUTH KERNEL ACPI processors=1 more=0 lapic=0xfee00000 ioapics=1 \
             ioapic=0xfec00000 overrides=5 pic=1 x2nmis=0 listed=6 read=6 skipped=0"
        );
    }

    #[test]
    fn the_hpet_table_is_kept_with_the_madt() {
        let bytes = handoff_bytes(Some(ROOT));
        let handoff = Handoff::read(&bytes).expect("readable");
        let memory = Captured {
            handoff,
            image: tables(),
        };
        let tables = read_tables(&memory.handoff, &memory, &mut |_| {}).expect("read");
        assert_eq!(tables.summary, QEMU);
        assert_eq!(tables.madt.table().signature(), *b"APIC");
        // Listed after the MADT, so the reading goes on past it.
        let (at, hpet) = tables.hpet.expect("QEMU lists an HPET");
        assert_eq!(at, 0x0F77_7000);
        let read = bismuth_timers::hpet::Description::read(hpet).expect("an HPET table");
        assert_eq!(read.base(), 0xFED0_0000);
        // Without it, none is kept and the MADT still is.
        let mut image = super::tests::tables();
        let start = (0x0F77_7000 - IMAGE) as usize;
        image[start..start + 4].copy_from_slice(b"XXXX");
        let memory = Captured {
            handoff: Handoff::read(&bytes).expect("readable"),
            image,
        };
        let tables = read_tables(&memory.handoff, &memory, &mut |_| {}).expect("read");
        assert!(tables.hpet.is_none());
        assert_eq!(tables.summary, QEMU);
    }

    /// Sets the byte at `at` of the table at `table` in `image` so that the
    /// table's `length` bytes sum to zero.
    fn fix(image: &mut [u8], table: u64, length: usize, at: usize) {
        let start = (table - IMAGE) as usize;
        let bytes = &mut image[start..start + length];
        bytes[at] = 0;
        let sum = bytes.iter().fold(0u8, |sum, b| sum.wrapping_add(*b));
        bytes[at] = sum.wrapping_neg();
    }

    fn put(image: &mut [u8], at: u64, value: &[u8]) {
        let start = (at - IMAGE) as usize;
        image[start..start + value.len()].copy_from_slice(value);
    }

    #[test]
    fn a_revision_0_root_pointer_leads_through_the_rsdt() {
        // The firmware's ACPI 1.0 root pointer, at 0x0F77E000 just before
        // the other: 20 bytes, naming the RSDT (section 5.2.5.3).
        let mut image = tables();
        let mut rsdp = [0u8; 20];
        rsdp[..8].copy_from_slice(b"RSD PTR ");
        rsdp[9..15].copy_from_slice(b"BOCHS ");
        rsdp[16..20].copy_from_slice(&(RSDT as u32).to_le_bytes());
        put(&mut image, 0x0F77_E000, &rsdp);
        fix(&mut image, 0x0F77_E000, 20, 8);
        assert_eq!(read_with(Some(0x0F77_E000), image.clone()), Ok(QEMU));
        // Revision 1 is read the same way.
        put(&mut image, 0x0F77_E000 + 15, &[1]);
        fix(&mut image, 0x0F77_E000, 20, 8);
        assert_eq!(read_with(Some(0x0F77_E000), image), Ok(QEMU));
    }

    #[test]
    fn no_root_pointer_is_an_error_of_its_own() {
        // Version 1.2 with zero, and version 1.1, which has no field: the
        // kernel needs version 1.2 for ACPI and refuses both the same way.
        assert_eq!(read_with(Some(0), tables()), Err(AcpiError::NoRoot));
        assert_eq!(read_with(None, tables()), Err(AcpiError::NoRoot));
    }

    fn refused(name: Name, at: u64, refusal: Refusal) -> Result<Summary, AcpiError> {
        Err(AcpiError::Refused { name, at, refusal })
    }

    fn bad(name: Name, at: u64, error: TableError) -> Result<Summary, AcpiError> {
        Err(AcpiError::Table { name, at, error })
    }

    #[test]
    fn a_root_pointer_out_of_acpi_memory_is_refused_before_it_is_read() {
        for (root, refusal) in [
            (0x8000_0000, Refusal::OutsideReach),
            (0x1800_0000, Refusal::LeftOut),
            (0xA_0000, Refusal::Uncovered),
            (0x1000, Refusal::NotAcpi),
            // The last 19 bytes of ACPI memory hold no whole root pointer.
            (0x0F78_0000 - 19, Refusal::NotAcpi),
        ] {
            assert_eq!(
                read_with(Some(root), tables()),
                refused(Name::RootPointer, root, refusal),
                "{root:#x}"
            );
        }
    }

    #[test]
    fn a_damaged_root_pointer_is_refused() {
        // Not a root pointer: the RSDT's first bytes.
        assert_eq!(
            read_with(Some(RSDT), tables()),
            bad(Name::RootPointer, RSDT, TableError::BadSignature)
        );
        let mut image = tables();
        put(&mut image, ROOT + 9, b"X");
        assert_eq!(
            read_with(Some(ROOT), image.clone()),
            bad(Name::RootPointer, ROOT, TableError::BadChecksum)
        );
        // A reserved byte past the first 20: only the extended sum fails.
        let mut image = tables();
        put(&mut image, ROOT + 33, &[0x55]);
        assert_eq!(
            read_with(Some(ROOT), image.clone()),
            bad(Name::RootPointer, ROOT, TableError::BadExtendedChecksum)
        );
        // A stated length that runs out of the tables' memory is refused
        // before it is read.
        put(&mut image, ROOT + 20, &0x1_0000u32.to_le_bytes());
        assert_eq!(
            read_with(Some(ROOT), image),
            refused(Name::RootPointer, ROOT, Refusal::NotAcpi)
        );
    }

    #[test]
    fn a_damaged_table_of_tables_is_refused() {
        let mut image = tables();
        put(&mut image, XSDT + 20, b"X");
        assert_eq!(
            read_with(Some(ROOT), image),
            bad(Name::Xsdt, XSDT, TableError::BadChecksum)
        );
        // The root pointer names the RSDT's address as its XSDT: the reader
        // reads an RSDT, which is not what the root pointer said.
        let mut image = tables();
        put(&mut image, ROOT + 24, &RSDT.to_le_bytes());
        fix(&mut image, ROOT, 36, 32);
        assert_eq!(
            read_with(Some(ROOT), image),
            bad(Name::Xsdt, RSDT, TableError::BadSignature)
        );
        // A length that reaches out of ACPI memory.
        let mut image = tables();
        put(&mut image, XSDT + 4, &0x10_0000u32.to_le_bytes());
        assert_eq!(
            read_with(Some(ROOT), image),
            refused(Name::Xsdt, XSDT, Refusal::NotAcpi)
        );
        // And one shorter than a header.
        let mut image = tables();
        put(&mut image, XSDT + 4, &35u32.to_le_bytes());
        assert_eq!(
            read_with(Some(ROOT), image),
            bad(Name::Xsdt, XSDT, TableError::LengthTooShort)
        );
    }

    /// Where QEMU's FACP and HPET table lie, the first and third tables the
    /// XSDT lists (`acpi/tests/data/qemu-q35.md`).
    const FACP: u64 = 0x0F77_9000;
    const HPET: u64 = 0x0F77_7000;

    /// What [`read_tables`] keeps of `image`'s tables, as addresses, and the
    /// tables it skipped.
    type Kept = (
        Result<(Summary, Option<u64>, Option<u64>), AcpiError>,
        Vec<Skip>,
    );

    fn kept(image: Vec<u8>) -> Kept {
        let bytes = handoff_bytes(Some(ROOT));
        let handoff = Handoff::read(&bytes).expect("readable");
        let memory = Captured { handoff, image };
        let mut skips = Vec::new();
        let read =
            read_tables(&memory.handoff, &memory, &mut |skip| skips.push(skip)).map(|tables| {
                (
                    tables.summary,
                    tables.hpet.map(|(at, _)| at),
                    tables.mcfg.map(|(at, _)| at),
                )
            });
        (read, skips)
    }

    /// QEMU's tables with the XSDT's entry `entry` changed to `address`.
    fn moved(entry: u64, address: u64) -> Vec<u8> {
        let mut image = tables();
        put(&mut image, XSDT + 36 + 8 * entry, &address.to_le_bytes());
        fix(&mut image, XSDT, 84, 9);
        image
    }

    /// QEMU's tables with the table at `at` stating `length`.
    fn stating(at: u64, length: u32) -> Vec<u8> {
        let mut image = tables();
        put(&mut image, at + 4, &length.to_le_bytes());
        image
    }

    /// QEMU's tables with a byte of the table at `at` changed, past its
    /// header, so that only its checksum fails.
    fn unsummed(at: u64) -> Vec<u8> {
        let mut image = tables();
        let start = (at - IMAGE) as usize + 36;
        image[start] ^= 0x01;
        image
    }

    fn skip(entry: u64, name: Name, at: u64, refusal: Refusal) -> Skip {
        Skip {
            entry,
            error: AcpiError::Refused { name, at, refusal },
        }
    }

    fn bad_skip(entry: u64, at: u64, error: TableError) -> Skip {
        Skip {
            entry,
            error: AcpiError::Table {
                name: Name::Listed,
                at,
                error,
            },
        }
    }

    /// QEMU's summary with `skipped` of its six tables skipped.
    fn with_skips(skipped: u64) -> Summary {
        Summary {
            read: 6 - skipped,
            skipped,
            ..QEMU
        }
    }

    const RESERVED_AT: u64 = 0x0F6E_D000;
    const PAST_REACH: u64 = 0x8000_0000;

    #[test]
    fn a_table_not_needed_that_cannot_be_read_is_skipped() {
        let found = Ok((with_skips(1), Some(HPET), Some(MCFG)));
        // The FACP, entry 0, moved to reserved memory and past the reach.
        assert_eq!(
            kept(moved(0, RESERVED_AT)),
            (
                found,
                vec![skip(0, Name::Listed, RESERVED_AT, Refusal::Uncovered)]
            )
        );
        assert_eq!(
            kept(moved(0, PAST_REACH)),
            (
                found,
                vec![skip(0, Name::Listed, PAST_REACH, Refusal::OutsideReach)]
            )
        );
        // In usable memory, and in a block the map leaves out.
        assert_eq!(
            kept(moved(0, 0x1000)).1,
            [skip(0, Name::Listed, 0x1000, Refusal::NotAcpi)]
        );
        assert_eq!(
            kept(moved(0, 0x1800_0000)).1,
            [skip(0, Name::Listed, 0x1800_0000, Refusal::LeftOut)]
        );
        // Stating a length of zero, shorter than its header.
        assert_eq!(
            kept(stating(FACP, 0)),
            (found, vec![bad_skip(0, FACP, TableError::LengthTooShort)])
        );
        // Its checksum failing is not looked for: only its header is read,
        // so it counts as read.
        assert_eq!(
            kept(unsummed(FACP)),
            (Ok((QEMU, Some(HPET), Some(MCFG))), vec![])
        );
        // The last entry, the BGRT, the same.
        assert_eq!(
            kept(moved(5, RESERVED_AT)),
            (
                found,
                vec![skip(5, Name::Listed, RESERVED_AT, Refusal::Uncovered)]
            )
        );
    }

    #[test]
    fn a_madt_that_cannot_be_read_stops_the_reading() {
        let none = |skips: Vec<Skip>| -> Kept {
            (
                Err(AcpiError::NoMadt {
                    name: Name::Xsdt,
                    at: XSDT,
                    skipped: 1,
                }),
                skips,
            )
        };
        // Its header unreadable: it cannot be told from a table the kernel
        // does without, so it is skipped, and then no MADT is listed.
        assert_eq!(
            kept(moved(1, RESERVED_AT)),
            none(vec![skip(1, Name::Listed, RESERVED_AT, Refusal::Uncovered)])
        );
        assert_eq!(
            kept(moved(1, PAST_REACH)),
            none(vec![skip(
                1,
                Name::Listed,
                PAST_REACH,
                Refusal::OutsideReach
            )])
        );
        assert_eq!(
            kept(stating(MADT, 0)),
            none(vec![bad_skip(1, MADT, TableError::LengthTooShort)])
        );
        // Its header read, the rest wrong: the error, with nothing skipped.
        assert_eq!(
            kept(unsummed(MADT)),
            (
                Err(AcpiError::Table {
                    name: Name::Madt,
                    at: MADT,
                    error: TableError::BadChecksum
                }),
                vec![]
            )
        );
        assert_eq!(
            kept(stating(MADT, 0x10_0000)),
            (
                Err(AcpiError::Refused {
                    name: Name::Madt,
                    at: MADT,
                    refusal: Refusal::NotAcpi
                }),
                vec![]
            )
        );
        // A skipped table before it does not stop it from being read.
        assert_eq!(
            kept(moved(0, RESERVED_AT)).0.map(|(s, ..)| s),
            Ok(with_skips(1))
        );
    }

    #[test]
    fn an_hpet_table_or_mcfg_that_cannot_be_read_is_skipped_and_not_kept() {
        for (entry, at, name) in [(2, HPET, Name::Hpet), (3, MCFG, Name::Mcfg)] {
            let missing = |summary: Summary| {
                let hpet = (entry != 2).then_some(HPET);
                let mcfg = (entry != 3).then_some(MCFG);
                Ok((summary, hpet, mcfg))
            };
            assert_eq!(
                kept(moved(entry, RESERVED_AT)),
                (
                    missing(with_skips(1)),
                    vec![skip(entry, Name::Listed, RESERVED_AT, Refusal::Uncovered)]
                ),
                "{name:?}"
            );
            assert_eq!(
                kept(moved(entry, PAST_REACH)),
                (
                    missing(with_skips(1)),
                    vec![skip(entry, Name::Listed, PAST_REACH, Refusal::OutsideReach)]
                ),
                "{name:?}"
            );
            assert_eq!(
                kept(stating(at, 0)),
                (
                    missing(with_skips(1)),
                    vec![bad_skip(entry, at, TableError::LengthTooShort)]
                ),
                "{name:?}"
            );
            // A header that reads, stating a length that runs out of ACPI
            // memory: refused before the whole is read, named as itself.
            assert_eq!(
                kept(stating(at, 0x10_0000)),
                (
                    missing(with_skips(1)),
                    vec![skip(entry, name, at, Refusal::NotAcpi)]
                ),
                "{name:?}"
            );
            // A failing checksum is for its own reader to find: it is kept.
            assert_eq!(
                kept(unsummed(at)),
                (Ok((QEMU, Some(HPET), Some(MCFG))), vec![]),
                "{name:?}"
            );
        }
        // The kept bytes with a failing checksum are refused by the
        // readers, which is where the kernel falls back.
        let image = unsummed(HPET);
        let start = (HPET - IMAGE) as usize;
        assert!(bismuth_timers::hpet::Description::read(&image[start..start + 56]).is_err());
        let image = unsummed(MCFG);
        let start = (MCFG - IMAGE) as usize;
        assert!(bismuth_pci::Mcfg::read(&image[start..start + 60]).is_err());
    }

    #[test]
    fn a_second_table_of_a_kind_is_used_when_the_first_cannot_be_read() {
        // The XSDT names the MCFG for its HPET entry too, after the FACP,
        // whose header is now unreadable: the first MCFG is read whole and
        // kept, the second only has its header read.
        let mut image = moved(0, RESERVED_AT);
        put(&mut image, XSDT + 36 + 16, &MCFG.to_le_bytes());
        fix(&mut image, XSDT, 84, 9);
        let (read, skips) = kept(image);
        let (summary, hpet, mcfg) = read.expect("read");
        assert_eq!((summary.read, summary.skipped), (5, 1));
        assert_eq!((hpet, mcfg), (None, Some(MCFG)));
        assert_eq!(skips.len(), 1);
        // The HPET table at entry 2 stating a length that runs out of ACPI
        // memory, and a good copy of it listed at entry 4 in place of the
        // WAET, in the free bytes of the image's first page: the copy is
        // kept.
        let original = tables()[(HPET - IMAGE) as usize..][..56].to_vec();
        let copy = IMAGE + 0x100;
        let mut image = stating(HPET, 0x10_0000);
        put(&mut image, copy, &original);
        put(&mut image, XSDT + 36 + 32, &copy.to_le_bytes());
        fix(&mut image, XSDT, 84, 9);
        let (read, skips) = kept(image);
        assert_eq!(read.map(|(_, hpet, _)| hpet), Ok(Some(copy)));
        assert_eq!(skips, [skip(2, Name::Hpet, HPET, Refusal::NotAcpi)]);
    }

    #[test]
    fn the_first_readable_table_of_a_kind_is_the_one_kept() {
        // A copy of each kept table listed again at entry 4, in place of
        // the WAET, in the free bytes of the image's first page: the first
        // listed is kept. The MADT's copy says there are no legacy
        // controllers, so a summary of it would differ.
        let copy = IMAGE + 0x100;
        for (at, length) in [(MADT, 120), (HPET, 56), (MCFG, 60)] {
            let mut image = tables();
            let original = image[(at - IMAGE) as usize..][..length].to_vec();
            put(&mut image, copy, &original);
            if at == MADT {
                put(&mut image, copy + 40, &[0]);
                fix(&mut image, copy, length, 9);
            }
            put(&mut image, XSDT + 36 + 32, &copy.to_le_bytes());
            fix(&mut image, XSDT, 84, 9);
            assert_eq!(
                kept(image),
                (Ok((QEMU, Some(HPET), Some(MCFG))), vec![]),
                "{at:#x}"
            );
        }
    }

    #[test]
    fn the_skip_lines_name_the_entry_the_table_and_why() {
        assert_eq!(
            skip_line(&skip(0, Name::Listed, RESERVED_AT, Refusal::Uncovered)).as_str(),
            "BISMUTH KERNEL ACPI SKIPPED entry 0: the table at 0xf6ed000 is in memory the \
             map does not cover"
        );
        assert_eq!(
            skip_line(&skip(3, Name::Mcfg, MCFG, Refusal::NotAcpi)).as_str(),
            "BISMUTH KERNEL ACPI SKIPPED entry 3: the MCFG at 0xf776000 is not in ACPI memory"
        );
        assert_eq!(
            skip_line(&skip(2, Name::Hpet, PAST_REACH, Refusal::OutsideReach)).as_str(),
            "BISMUTH KERNEL ACPI SKIPPED entry 2: the HPET table at 0x80000000 reaches past \
             the map of physical memory"
        );
        assert_eq!(
            skip_line(&bad_skip(5, FACP, TableError::LengthTooShort)).as_str(),
            "BISMUTH KERNEL ACPI SKIPPED entry 5: the table at 0xf779000 states a length \
             shorter than its fields"
        );
        let longest = skip_line(&Skip {
            entry: u64::MAX,
            error: AcpiError::Refused {
                name: Name::Hpet,
                at: u64::MAX,
                refusal: Refusal::OutsideReach,
            },
        });
        assert!(longest.as_str().ends_with("physical memory"));
        assert!(longest.as_str().len() < Line::CAPACITY);
        // At most eight lines, then one with the rest's count.
        assert_eq!(SKIPS_SHOWN, 8);
        assert!(more_skipped_line(0).is_none());
        assert!(more_skipped_line(8).is_none());
        assert_eq!(
            more_skipped_line(9).expect("a line").as_str(),
            "BISMUTH KERNEL ACPI SKIPPED 1 more"
        );
        assert_eq!(
            more_skipped_line(u64::MAX).expect("a line").as_str(),
            "BISMUTH KERNEL ACPI SKIPPED 18446744073709551607 more"
        );
    }

    #[test]
    fn every_skip_is_counted_however_many() {
        // A table of tables of 400 entries, all of them on the legacy hole,
        // but for one, the MADT: one call each, in order.
        let mut image = tables();
        let count = 400u64;
        let mut list = vec![0u8; 36];
        list[..4].copy_from_slice(b"XSDT");
        for entry in 0..count {
            let at = if entry == 200 { MADT } else { 0xA_0000 + entry };
            list.extend_from_slice(&at.to_le_bytes());
        }
        let length = list.len() as u32;
        list[4..8].copy_from_slice(&length.to_le_bytes());
        // Where the tables' copy has room: the image's first page, after
        // the BGRT's 56 bytes, which this list's 3,236 fit in.
        let at = IMAGE + 0x100;
        put(&mut image, at, &list);
        fix(&mut image, at, list.len(), 9);
        // The XSDT's address lies past the first 20 bytes, so only the
        // extended checksum changes.
        put(&mut image, ROOT + 24, &at.to_le_bytes());
        fix(&mut image, ROOT, 36, 32);
        let bytes = handoff_bytes(Some(ROOT));
        let handoff = Handoff::read(&bytes).expect("readable");
        let memory = Captured { handoff, image };
        let mut entries = Vec::new();
        let tables = read_tables(&memory.handoff, &memory, &mut |skip| {
            entries.push(skip.entry)
        })
        .expect("read");
        assert_eq!(
            (
                tables.summary.listed,
                tables.summary.read,
                tables.summary.skipped
            ),
            (count, 1, count - 1)
        );
        assert_eq!(
            entries,
            (0..count).filter(|&e| e != 200).collect::<Vec<_>>()
        );
    }

    #[test]
    fn a_damaged_madt_is_refused() {
        // The byte the boot stage's `damage-madt` feature flips: the low
        // byte of the OEM revision, at 24.
        let mut image = tables();
        let byte = image[(MADT - IMAGE) as usize + 24] ^ 0x01;
        put(&mut image, MADT + 24, &[byte]);
        assert_eq!(
            read_with(Some(ROOT), image),
            bad(Name::Madt, MADT, TableError::BadChecksum)
        );
        // A length past ACPI memory is refused before the whole is read.
        let mut image = tables();
        put(&mut image, MADT + 4, &0x10_0000u32.to_le_bytes());
        assert_eq!(
            read_with(Some(ROOT), image),
            refused(Name::Madt, MADT, Refusal::NotAcpi)
        );
        // An entry whose length is zero.
        let mut image = tables();
        put(&mut image, MADT + 45, &[0]);
        fix(&mut image, MADT, 120, 9);
        assert_eq!(
            read_with(Some(ROOT), image),
            bad(Name::Madt, MADT, TableError::EntryTooShort { offset: 44 })
        );
    }

    #[test]
    fn no_madt_is_an_error_of_its_own() {
        // The MADT's signature changed, its checksum kept: the XSDT lists
        // no table named `APIC`.
        let mut image = tables();
        put(&mut image, MADT + 3, b"X");
        fix(&mut image, MADT, 120, 9);
        assert_eq!(
            read_with(Some(ROOT), image),
            Err(AcpiError::NoMadt {
                name: Name::Xsdt,
                at: XSDT,
                skipped: 0,
            })
        );
    }

    /// Where QEMU's MCFG lies (`acpi/tests/data/qemu-q35.md`), the fourth
    /// table the XSDT lists, after the FACP, the MADT and the HPET.
    const MCFG: u64 = 0x0F77_6000;

    #[test]
    fn the_mcfg_is_kept_whole() {
        let bytes = handoff_bytes(Some(ROOT));
        let handoff = Handoff::read(&bytes).expect("readable");
        let memory = Captured {
            handoff,
            image: tables(),
        };
        let tables = read_tables(&memory.handoff, &memory, &mut |_| {}).expect("read");
        let (at, bytes) = tables.mcfg.expect("listed");
        assert_eq!(at, MCFG);
        // Its stated length, exactly, from its own header.
        assert_eq!(bytes.len(), 60);
        assert_eq!(&bytes[..4], b"MCFG");
        // Through the RSDT the same: the revision 0 root pointer.
        let mut image = super::tests::tables();
        let mut rsdp = [0u8; 20];
        rsdp[..8].copy_from_slice(b"RSD PTR ");
        rsdp[16..20].copy_from_slice(&(RSDT as u32).to_le_bytes());
        put(&mut image, 0x0F77_E000, &rsdp);
        fix(&mut image, 0x0F77_E000, 20, 8);
        let bytes = handoff_bytes(Some(0x0F77_E000));
        let memory = Captured {
            handoff: Handoff::read(&bytes).expect("readable"),
            image,
        };
        let tables = read_tables(&memory.handoff, &memory, &mut |_| {}).expect("read");
        assert_eq!(tables.mcfg.map(|(at, _)| at), Some(MCFG));
        // The MCFG's signature changed: none is listed, and that is no
        // skip.
        let mut image = super::tests::tables();
        put(&mut image, MCFG + 3, b"X");
        assert_eq!(kept(image), (Ok((QEMU, Some(HPET), None)), vec![]));
    }

    /// A MADT of `revision` with these entries, written from section
    /// 5.2.12 at offsets given here: the local APIC address at 36, the
    /// flags at 40, the entries from 44.
    fn madt(revision: u8, flags: u32, entries: &[&[u8]]) -> Vec<u8> {
        let mut table = vec![0u8; 44];
        table[..4].copy_from_slice(b"APIC");
        table[8] = revision;
        table[36..40].copy_from_slice(&0xFEE0_0000u32.to_le_bytes());
        table[40..44].copy_from_slice(&flags.to_le_bytes());
        for entry in entries {
            table.extend_from_slice(entry);
        }
        let length = table.len() as u32;
        table[4..8].copy_from_slice(&length.to_le_bytes());
        let sum = table.iter().fold(0u8, |sum, b| sum.wrapping_add(*b));
        table[9] = sum.wrapping_neg();
        table
    }

    /// Section 5.2.12.2: type 0, length 8, UID, APIC ID, flags.
    fn local(id: u8, flags: u8) -> [u8; 8] {
        [0, 8, id, id, flags, 0, 0, 0]
    }

    /// Section 5.2.12.12: type 9, length 16, reserved, x2APIC ID, flags,
    /// UID.
    fn x2(id: u32, flags: u8) -> [u8; 16] {
        let mut e = [0u8; 16];
        e[..2].copy_from_slice(&[9, 16]);
        e[4..8].copy_from_slice(&id.to_le_bytes());
        e[8] = flags;
        e[12..16].copy_from_slice(&id.to_le_bytes());
        e
    }

    fn summary_of(table: &[u8]) -> Summary {
        summarize(&Madt::read(table).expect("a MADT"))
    }

    #[test]
    fn processors_count_once_and_only_when_enabled() {
        // Enabled, disabled, enabled; x2APIC entries for IDs 300 and 301,
        // one enabled; and one for ID 0, which a local APIC entry already
        // lists, enabled, so not counted again.
        let table = madt(
            3,
            0,
            &[
                &local(0, 1),
                &local(1, 0),
                &local(2, 1),
                &x2(300, 1),
                &x2(301, 0),
                &x2(0, 1),
            ],
        );
        let summary = summary_of(&table);
        assert_eq!((summary.processors, summary.more), (3, 0));
        // An x2APIC entry whose ID no local entry has counts, whatever the
        // ID.
        let table = madt(3, 0, &[&x2(7, 1)]);
        assert_eq!(summary_of(&table).processors, 1);
    }

    #[test]
    fn an_id_listed_twice_in_one_form_is_one_processor() {
        // Local APIC ID 4 twice, enabled both times; ID 5 disabled, then
        // enabled: the first entry decides, so it is not counted.
        let table = madt(
            3,
            0,
            &[&local(4, 1), &local(4, 1), &local(5, 0), &local(5, 1)],
        );
        assert_eq!(summary_of(&table).processors, 1);
        // The same for x2APIC IDs, at both ends of the range checked.
        let last = X2APIC_IDS_CHECKED - 1;
        let table = madt(
            3,
            0,
            &[
                &x2(300, 1),
                &x2(300, 1),
                &x2(last, 1),
                &x2(last, 1),
                &x2(0, 1),
                &x2(0, 1),
            ],
        );
        assert_eq!(summary_of(&table).processors, 3);
        // An ID in both forms is the local APIC entry's, whatever the
        // order and the flags.
        let table = madt(3, 0, &[&x2(9, 1), &local(9, 0), &x2(9, 1)]);
        assert_eq!(summary_of(&table).processors, 0);
        // The range is 32,768 IDs: 32,767 is checked, 32,768 is not.
        assert_eq!(X2APIC_IDS_CHECKED, 32_768);
        let table = madt(3, 0, &[&x2(32_767, 1), &x2(32_767, 1)]);
        assert_eq!(summary_of(&table).processors, 1);
        // Past the range checked, an x2APIC ID listed twice counts twice.
        let table = madt(
            3,
            0,
            &[
                &x2(X2APIC_IDS_CHECKED, 1),
                &x2(X2APIC_IDS_CHECKED, 1),
                &x2(u32::MAX, 1),
            ],
        );
        assert_eq!(summary_of(&table).processors, 3);
    }

    #[test]
    fn the_processor_count_takes_time_in_line_with_the_entries() {
        // 16,000 x2APIC entries and as many local APIC entries that none
        // of them matches: compared pairwise this took 24 s; two passes
        // over them take a moment. Every x2APIC ID is listed twice.
        let x2s: Vec<[u8; 16]> = (0..16_000u32).map(|n| x2(1000 + n / 2, 1)).collect();
        let locals: Vec<[u8; 8]> = (0..16_000u32).map(|n| local((n % 200) as u8, 1)).collect();
        let entries: Vec<&[u8]> = x2s
            .iter()
            .map(|e| &e[..])
            .chain(locals.iter().map(|e| &e[..]))
            .collect();
        let table = madt(3, 0, &entries);
        let start = std::time::Instant::now();
        let summary = summary_of(&table);
        let took = start.elapsed();
        assert_eq!(summary.processors, 8_000 + 200);
        assert!(took < std::time::Duration::from_millis(500), "{took:?}");
    }

    #[test]
    fn x2apic_nmi_entries_are_counted() {
        // Section 5.2.12.13: type 10, length 12, flags, UID at 4, LINT at 8.
        let nmi = |uid: u32, lint: u8| {
            let mut e = [0u8; 12];
            e[..2].copy_from_slice(&[10, 12]);
            e[4..8].copy_from_slice(&uid.to_le_bytes());
            e[8] = lint;
            e
        };
        let table = madt(3, 0, &[&local(0, 1), &nmi(u32::MAX, 1), &nmi(7, 0)]);
        let summary = summary_of(&table);
        assert_eq!((summary.x2nmis, summary.processors), (2, 1));
        let line = summary_line(&summary);
        assert!(
            line.as_str().contains(" pic=0 x2nmis=2 "),
            "{}",
            line.as_str()
        );
    }

    #[test]
    fn online_capable_counts_only_from_revision_5_and_only_when_disabled() {
        // Disabled and online capable (bit 1), enabled and online capable,
        // disabled and not: in local and x2APIC form.
        let entries: [&[u8]; 4] = [&local(0, 2), &local(1, 3), &local(2, 0), &x2(400, 2)];
        for (revision, more) in [(3, 0), (4, 0), (5, 2), (6, 2)] {
            let summary = summary_of(&madt(revision, 0, &entries));
            assert_eq!(
                (summary.processors, summary.more),
                (1, more),
                "revision {revision}"
            );
        }
    }

    #[test]
    fn the_local_address_override_replaces_the_32_bit_field() {
        // Section 5.2.12.8: type 5, length 12, reserved, the address.
        let mut first = [0u8; 12];
        first[..2].copy_from_slice(&[5, 12]);
        first[4..].copy_from_slice(&0x1_FEE0_0000u64.to_le_bytes());
        let mut second = first;
        second[4..].copy_from_slice(&0x2_FEE0_0000u64.to_le_bytes());
        assert_eq!(summary_of(&madt(3, 0, &[])).local, 0xFEE0_0000);
        assert_eq!(summary_of(&madt(3, 0, &[&first])).local, 0x1_FEE0_0000);
        assert_eq!(
            summary_of(&madt(3, 0, &[&first, &second])).local,
            0x1_FEE0_0000
        );
        let line = summary_line(&summary_of(&madt(3, 0, &[&first])));
        assert!(
            line.as_str().contains(" lapic=0x1fee00000 "),
            "{}",
            line.as_str()
        );
    }

    #[test]
    fn io_controllers_and_overrides_are_counted_and_the_first_named() {
        // Section 5.2.12.3: type 1, length 12, ID, reserved, address, base.
        let io = |address: u32| {
            let mut e = [0u8; 12];
            e[..2].copy_from_slice(&[1, 12]);
            e[4..8].copy_from_slice(&address.to_le_bytes());
            e
        };
        // Section 5.2.12.5: type 2, length 10.
        let source = [2, 10, 0, 0, 2, 0, 0, 0, 0, 0];
        let table = madt(
            3,
            0,
            &[&io(0xFEC0_0000), &source, &io(0xFEC1_0000), &source],
        );
        let summary = summary_of(&table);
        assert_eq!(
            (
                summary.io,
                summary.first_io,
                summary.overrides,
                summary.legacy
            ),
            (2, Some(0xFEC0_0000), 2, false)
        );
        let none = summary_of(&madt(3, 1, &[]));
        assert_eq!(
            summary_line(&none).as_str(),
            "BISMUTH KERNEL ACPI processors=0 more=0 lapic=0xfee00000 ioapics=0 \
             ioapic=none overrides=0 pic=1 x2nmis=0 listed=0 read=0 skipped=0"
        );
    }

    #[test]
    fn the_error_lines_name_the_table_where_it_is_and_what_is_wrong() {
        let text = |error: AcpiError| error_line(&error).as_str().to_string();
        assert_eq!(
            text(AcpiError::NoRoot),
            "BISMUTH KERNEL ACPI ERROR: the hand-off gives no root pointer"
        );
        for (refusal, line) in [
            (
                Refusal::OutsideReach,
                "the root pointer at 0x80000000 reaches past the map of physical memory",
            ),
            (
                Refusal::LeftOut,
                "the root pointer at 0x80000000 is in a 2 MiB block the map leaves out",
            ),
            (
                Refusal::Uncovered,
                "the root pointer at 0x80000000 is in memory the map does not cover",
            ),
            (
                Refusal::NotAcpi,
                "the root pointer at 0x80000000 is not in ACPI memory",
            ),
        ] {
            let error = AcpiError::Refused {
                name: Name::RootPointer,
                at: 0x8000_0000,
                refusal,
            };
            assert_eq!(text(error), format!("BISMUTH KERNEL ACPI ERROR: {line}"));
        }
        assert_eq!(
            text(AcpiError::Table {
                name: Name::Madt,
                at: MADT,
                error: TableError::BadChecksum
            }),
            "BISMUTH KERNEL ACPI ERROR: the MADT at 0xf778000 fails its checksum"
        );
        assert_eq!(
            text(AcpiError::NoMadt {
                name: Name::Rsdt,
                at: RSDT,
                skipped: 0,
            }),
            "BISMUTH KERNEL ACPI ERROR: the RSDT at 0xf77d074 lists no MADT"
        );
        assert_eq!(
            text(AcpiError::NoMadt {
                name: Name::Xsdt,
                at: XSDT,
                skipped: 1,
            }),
            "BISMUTH KERNEL ACPI ERROR: the XSDT at 0xf77d0e8 lists no MADT it could read; \
             tables skipped: 1"
        );
        let longest = error_line(&AcpiError::NoMadt {
            name: Name::Xsdt,
            at: u64::MAX,
            skipped: u64::MAX,
        });
        assert!(
            longest
                .as_str()
                .ends_with("tables skipped: 18446744073709551615")
        );
        // Every error reads differently, and the longest fits.
        let errors = [
            TableError::Truncated,
            TableError::BadSignature,
            TableError::BadChecksum,
            TableError::BadExtendedChecksum,
            TableError::LengthTooShort,
            TableError::LengthPastEnd,
            TableError::NoRootTable,
            TableError::PartialEntry,
            TableError::EntryTooShort { offset: 44 },
            TableError::EntryPastEnd { offset: 44 },
        ];
        let mut texts: Vec<String> = errors
            .map(|error| {
                text(AcpiError::Table {
                    name: Name::Listed,
                    at: 0,
                    error,
                })
            })
            .to_vec();
        texts.sort();
        texts.dedup();
        assert_eq!(texts.len(), errors.len());
        let longest = error_line(&AcpiError::Table {
            name: Name::RootPointer,
            at: u64::MAX,
            error: TableError::EntryPastEnd { offset: usize::MAX },
        });
        assert!(longest.as_str().ends_with("18446744073709551615"));
        assert!(longest.as_str().len() < Line::CAPACITY);
    }

    #[test]
    fn hexadecimal_numbers_have_no_leading_zeros() {
        for (value, text) in [
            (0, "0x0"),
            (0xA, "0xa"),
            (0xF, "0xf"),
            (0x10, "0x10"),
            (0xF77_8000, "0xf778000"),
            (u64::MAX, "0xffffffffffffffff"),
        ] {
            assert_eq!(Line::new("").push_hex(value).as_str(), text);
        }
        assert_eq!(Line::new("").push_decimal(0).as_str(), "0");
        assert_eq!(
            Line::new("").push_decimal(u64::MAX).as_str(),
            "18446744073709551615"
        );
    }
}
