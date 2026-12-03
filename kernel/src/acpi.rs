//! What the kernel reads of the ACPI tables, and what it prints of them:
//! from the root pointer the hand-off names, the table of tables (the XSDT
//! when the root pointer has one, else the RSDT), then the interrupt
//! controller table (MADT) it lists, which the kernel needs, and the HPET
//! table and the MCFG, which it can do without; of each of the three the
//! first copy listed that its reader accepts is kept, and a listed table
//! it cannot read or that is refused is passed over with a line of its own.
//! Every byte of the tables is parsed by the `bismuth-acpi` library, and the
//! HPET table's and the MCFG's own fields by `bismuth-timers` and
//! `bismuth-pci`; this file decides which bytes may be read, in what order,
//! and what the lines say (`docs/kernel.md`, "The ACPI tables").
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
    /// Every MADT listed was refused: `tried` of them, the last at `at`
    /// for `why`.
    NoGoodMadt {
        /// The last one's physical address.
        at: u64,
        /// Why it was refused.
        why: Why,
        /// How many MADTs were listed and refused.
        tried: u64,
    },
    /// The `bismuth-timers` reader refused the HPET table at `at`.
    Hpet {
        /// Its physical address.
        at: u64,
        /// What the reader returned.
        error: bismuth_timers::Error,
    },
    /// The `bismuth-pci` reader refused the MCFG at `at`.
    Mcfg {
        /// Its physical address.
        at: u64,
        /// What the reader returned.
        error: bismuth_pci::Error,
    },
}

/// Why a MADT was refused: its bytes may not be read, or the reader
/// refused them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Why {
    /// Its stated length runs out of what may be read.
    Refused(Refusal),
    /// The reader refused it.
    Table(TableError),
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

/// A table the kernel can do without, as the reading left it: the first
/// listed copy its reader accepted, or why there is none.
#[derive(Debug, Clone, Copy)]
pub enum Optional<T> {
    /// The first copy listed that its reader accepted, as the reader
    /// returned it: nothing later reads it again.
    Accepted(T),
    /// Copies were listed and every one was refused: why the last one was,
    /// so that the line saying the kernel does without it can say why even
    /// when its skip line was past [`SKIPS_SHOWN`].
    Refused(AcpiError),
    /// None is listed, or none whose header could be read.
    Unlisted,
}

impl<T> Optional<T> {
    /// The accepted table, if there is one.
    pub fn accepted(&self) -> Option<&T> {
        match self {
            Optional::Accepted(table) => Some(table),
            _ => None,
        }
    }

    /// Whether no copy has been accepted yet, so that the next one listed
    /// is to be tried.
    fn open(&self) -> bool {
        !matches!(self, Optional::Accepted(_))
    }
}

/// What the kernel keeps of the ACPI tables: the MADT's summary with the
/// reading's counts, the MADT itself, and the HPET table and the MCFG, each
/// the first listed copy its own reader accepted, or why there is none.
#[derive(Debug, Clone, Copy)]
pub struct Tables<'a> {
    /// What [`summarize`] counts, and how many tables were listed, read and
    /// skipped.
    pub summary: Summary,
    /// The MADT, checked.
    pub madt: Madt<'a>,
    /// The HPET table, checked by the `bismuth-timers` reader.
    pub hpet: Optional<bismuth_timers::hpet::Description<'a>>,
    /// The MCFG, checked by the `bismuth-pci` reader.
    pub mcfg: Optional<bismuth_pci::Mcfg<'a>>,
}

/// Reads the root pointer `handoff` names, the table of tables it names,
/// and the header of every table that lists, in order, through `memory`.
/// Each table is read in two steps: its header, whose length says how many
/// bytes the whole table takes, then exactly that many; the root pointer in
/// up to three, as [`Rsdp::length`] asks. A MADT, an HPET table or an MCFG
/// listed before one of its kind has been accepted is read whole and given
/// to its own reader (`bismuth-acpi`'s, `bismuth-timers`' and
/// `bismuth-pci`'s); the first copy of each kind its reader accepts is the
/// one kept. The MADT is counted ([`summarize`]).
///
/// The kernel needs the root pointer, the table of tables and the MADT: any
/// of the first two that may not be read or is malformed is the error
/// returned. Any listed table that may not be read (a header outside ACPI
/// memory or stating a length shorter than a header) is handed to
/// `skipped` and passed over, and so is a copy of a kept kind whose stated
/// length runs out of ACPI memory or that its reader refuses: a later copy
/// of its kind is tried instead. When no MADT is accepted the error is
/// [`AcpiError::NoGoodMadt`], with the last one's reason and how many were
/// tried, or, if none had a header that could be read,
/// [`AcpiError::NoMadt`], with the count of tables skipped. An HPET table
/// or MCFG none of whose copies is accepted is [`Optional::Refused`] with
/// the last reason, and one not listed [`Optional::Unlisted`]. The bodies
/// of the tables not kept are not read, so their checksums are not checked.
pub fn read_tables<'m, M: Memory>(
    handoff: &Handoff,
    memory: &'m M,
    skipped: &mut impl FnMut(Skip),
) -> Result<Tables<'m>, AcpiError> {
    let kept = keep_tables(handoff, memory, skipped)?;
    Ok(Tables {
        summary: Summary {
            listed: kept.listed,
            read: kept.read,
            skipped: kept.skipped,
            ..summarize(&kept.madt)
        },
        madt: kept.madt,
        hpet: kept.hpet,
        mcfg: kept.mcfg,
    })
}

/// What [`keep_tables`] found: the tables kept, and how many tables were
/// listed, read and skipped.
struct Kept<'a> {
    madt: Madt<'a>,
    hpet: Optional<bismuth_timers::hpet::Description<'a>>,
    mcfg: Optional<bismuth_pci::Mcfg<'a>>,
    listed: u64,
    read: u64,
    skipped: u64,
}

/// The reading of [`read_tables`] up to the MADT's count. A function of its
/// own, never inlined, so that its frame is gone before [`summarize`]'s,
/// with its 4 KiB bitmap, is on the stack.
#[inline(never)]
fn keep_tables<'m, M: Memory>(
    handoff: &Handoff,
    memory: &'m M,
    skipped: &mut impl FnMut(Skip),
) -> Result<Kept<'m>, AcpiError> {
    let (name, list_at, list) = table_list(handoff, memory)?;
    let mut madt: Optional<Madt> = Optional::Unlisted;
    let mut hpet = Optional::Unlisted;
    let mut mcfg = Optional::Unlisted;
    let mut tried = 0u64;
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
        let refused = match signature {
            MADT_SIGNATURE if madt.open() => {
                tried = tried.saturating_add(1);
                accept(&mut madt, memory, Name::Madt, address, |bytes| {
                    Madt::read(bytes).map_err(|error| table_error(Name::Madt, address, error))
                })
            }
            HPET_SIGNATURE if hpet.open() => accept(&mut hpet, memory, Name::Hpet, address, |b| {
                bismuth_timers::hpet::Description::read(b)
                    .map_err(|error| AcpiError::Hpet { at: address, error })
            }),
            MCFG_SIGNATURE if mcfg.open() => accept(&mut mcfg, memory, Name::Mcfg, address, |b| {
                bismuth_pci::Mcfg::read(b).map_err(|error| AcpiError::Mcfg { at: address, error })
            }),
            _ => None,
        };
        match refused {
            Some(error) => skip(error),
            None => read = read.saturating_add(1),
        }
    }
    let madt = match madt {
        Optional::Accepted(table) => table,
        Optional::Refused(last) => return Err(no_good_madt(last, tried)),
        Optional::Unlisted => {
            return Err(AcpiError::NoMadt {
                name,
                at: list_at,
                skipped: skips,
            });
        }
    };
    Ok(Kept {
        madt,
        hpet,
        mcfg,
        listed,
        read,
        skipped: skips,
    })
}

/// Reads the table `name` at `at` whole through `memory` and gives it to
/// `reader`: if it accepts, `slot` holds it; if not, or if the table may
/// not be read, `slot` holds why, which is also returned for the skip.
fn accept<'m, M: Memory, T>(
    slot: &mut Optional<T>,
    memory: &'m M,
    name: Name,
    at: u64,
    reader: impl FnOnce(&'m [u8]) -> Result<T, AcpiError>,
) -> Option<AcpiError> {
    match table(memory, name, at).and_then(reader) {
        Ok(table) => {
            *slot = Optional::Accepted(table);
            None
        }
        Err(error) => {
            *slot = Optional::Refused(error);
            Some(error)
        }
    }
}

/// The error when every one of `tried` MADTs was refused, the last for
/// `last`.
fn no_good_madt(last: AcpiError, tried: u64) -> AcpiError {
    let at_why = |at, why| AcpiError::NoGoodMadt { at, why, tried };
    match last {
        AcpiError::Refused { at, refusal, .. } => at_why(at, Why::Refused(refusal)),
        AcpiError::Table { at, error, .. } => at_why(at, Why::Table(error)),
        // A MADT is refused only by the reading or by its reader, so no
        // other error reaches here; it would be returned as it is.
        other => other,
    }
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
/// listed=<n> read=<n> skipped=<n> stack=<bytes>`, the last how deep below
/// the stack's top the reading took the stack.
pub fn summary_line(summary: &Summary, stack: u64) -> Line {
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
        .push_decimal(summary.skipped)
        .push(" stack=")
        .push_decimal(stack);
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

/// Which skipped tables get a line: the first [`SKIPS_SHOWN`], then one
/// line with the count of the rest. The reason a skipped HPET table or MCFG
/// was refused is not only on its skip line: [`Optional::Refused`] keeps
/// the last one for the line that says the kernel does without it.
#[derive(Debug, Default)]
pub struct SkipLines {
    /// How many skips it has been given.
    skipped: u64,
}

impl SkipLines {
    /// No skips yet.
    pub fn new() -> SkipLines {
        SkipLines { skipped: 0 }
    }

    /// Counts `skip`, and gives its line if it is among the first
    /// [`SKIPS_SHOWN`].
    pub fn line(&mut self, skip: &Skip) -> Option<Line> {
        let shown = self.skipped < SKIPS_SHOWN;
        self.skipped = self.skipped.saturating_add(1);
        shown.then(|| skip_line(skip))
    }

    /// Once the reading is over, `BISMUTH KERNEL ACPI SKIPPED <n> more`
    /// with the count of the skips that had no line, if any.
    pub fn more(&self) -> Option<Line> {
        more_skipped_line(self.skipped)
    }
}

/// After `skipped` tables were skipped, the line that says how many had no
/// line of their own, `BISMUTH KERNEL ACPI SKIPPED <n> more`, if any.
fn more_skipped_line(skipped: u64) -> Option<Line> {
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
        AcpiError::NoGoodMadt { at, .. } => (Name::Madt, at),
        AcpiError::Hpet { at, .. } => (Name::Hpet, at),
        AcpiError::Mcfg { at, .. } => (Name::Mcfg, at),
    };
    line.push("the ")
        .push(name.text())
        .push(" at ")
        .push_hex(at)
        .push(" ");
    match *error {
        AcpiError::Refused { refusal, .. } => push_refusal(line, refusal),
        AcpiError::Table { error, .. } => push_table_error(line, error),
        AcpiError::NoMadt { skipped, .. } => {
            line.push("lists no MADT");
            if skipped > 0 {
                line.push(" it could read; tables skipped: ")
                    .push_decimal(skipped);
            }
        }
        AcpiError::NoGoodMadt { why, tried, .. } => {
            match why {
                Why::Refused(refusal) => push_refusal(line, refusal),
                Why::Table(error) => push_table_error(line, error),
            }
            // One tried is the MADT the line names.
            if tried > 1 {
                line.push("; MADTs tried: ").push_decimal(tried);
            }
        }
        AcpiError::Hpet { error, .. } => match error {
            bismuth_timers::Error::Table(error) => push_table_error(line, error),
            bismuth_timers::Error::BadSignature => push_table_error(line, TableError::BadSignature),
            bismuth_timers::Error::Truncated => {
                line.push("is shorter than its 56 bytes");
            }
            bismuth_timers::Error::BaseNotInMemory => {
                line.push("puts the registers outside memory");
            }
            _ => {
                line.push("is refused by the reader");
            }
        },
        AcpiError::Mcfg { error, .. } => match error {
            bismuth_pci::Error::Table(error) => push_table_error(line, error),
            bismuth_pci::Error::BadSignature => push_table_error(line, TableError::BadSignature),
            bismuth_pci::Error::Truncated => {
                line.push("is shorter than its reserved bytes");
            }
            bismuth_pci::Error::PartialEntry => push_table_error(line, TableError::PartialEntry),
            _ => {
                line.push("is refused by the reader");
            }
        },
        AcpiError::NoRoot => {}
    }
}

/// Adds why a range may not be read.
fn push_refusal(line: &mut Line, refusal: Refusal) {
    line.push(match refusal {
        Refusal::OutsideReach => "reaches past the map of physical memory",
        Refusal::LeftOut => "is in a 2 MiB block the map leaves out",
        Refusal::Uncovered => "is in memory the map does not cover",
        Refusal::NotAcpi => "is not in ACPI memory",
    });
}

/// Adds what the ACPI reader refused.
fn push_table_error(line: &mut Line, error: TableError) {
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
            summary_line(&summary, 16_328).as_str(),
            "BISMUTH KERNEL ACPI processors=1 more=0 lapic=0xfee00000 ioapics=1 \
             ioapic=0xfec00000 overrides=5 pic=1 x2nmis=0 listed=6 read=6 skipped=0 \
             stack=16328"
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
        let read = tables.hpet.accepted().expect("QEMU lists an HPET");
        assert_eq!(at_in(&memory, read.table().bytes()), 0x0F77_7000);
        // Already read by its reader: what the clock is given.
        assert_eq!(read.base(), 0xFED0_0000);
        assert_eq!(read.table().bytes().len(), 56);
        // Without it, none is kept and the MADT still is.
        let mut image = super::tests::tables();
        let start = (0x0F77_7000 - IMAGE) as usize;
        image[start..start + 4].copy_from_slice(b"XXXX");
        let memory = Captured {
            handoff: Handoff::read(&bytes).expect("readable"),
            image,
        };
        let tables = read_tables(&memory.handoff, &memory, &mut |_| {}).expect("read");
        assert!(matches!(tables.hpet, Optional::Unlisted));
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
        let result = read_with(Some(ROOT), image);
        assert_eq!(
            result,
            bad(Name::RootPointer, ROOT, TableError::BadChecksum)
        );
        assert_eq!(
            error_line(&result.unwrap_err()).as_str(),
            "BISMUTH KERNEL ACPI ERROR: the root pointer at 0xf77e014 fails its checksum"
        );
        // A reserved byte past the first 20: only the extended sum fails.
        let mut image = tables();
        put(&mut image, ROOT + 33, &[0x55]);
        let result = read_with(Some(ROOT), image.clone());
        assert_eq!(
            result,
            bad(Name::RootPointer, ROOT, TableError::BadExtendedChecksum)
        );
        assert_eq!(
            error_line(&result.unwrap_err()).as_str(),
            "BISMUTH KERNEL ACPI ERROR: the root pointer at 0xf77e014 fails its extended checksum"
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
                let (hpet, mcfg) = kept_at(&memory, &tables);
                (tables.summary, hpet, mcfg)
            });
        (read, skips)
    }

    /// The physical address of `bytes`, lent from `memory`'s image.
    fn at_in(memory: &Captured, bytes: &[u8]) -> u64 {
        bytes.as_ptr() as u64 - memory.image.as_ptr() as u64 + IMAGE
    }

    /// Where the HPET table and the MCFG `tables` kept lie, if it kept them.
    fn kept_at(memory: &Captured, tables: &Tables) -> (Option<u64>, Option<u64>) {
        (
            tables
                .hpet
                .accepted()
                .map(|hpet| at_in(memory, hpet.table().bytes())),
            tables
                .mcfg
                .accepted()
                .map(|mcfg| at_in(memory, mcfg.table().bytes())),
        )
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
        // Its header read, the rest wrong: skipped, as a later copy might
        // be good, and then the error names it, the one MADT tried.
        assert_eq!(
            kept(unsummed(MADT)),
            (
                Err(AcpiError::NoGoodMadt {
                    at: MADT,
                    why: Why::Table(TableError::BadChecksum),
                    tried: 1
                }),
                vec![Skip {
                    entry: 1,
                    error: AcpiError::Table {
                        name: Name::Madt,
                        at: MADT,
                        error: TableError::BadChecksum
                    }
                }]
            )
        );
        assert_eq!(
            kept(stating(MADT, 0x10_0000)),
            (
                Err(AcpiError::NoGoodMadt {
                    at: MADT,
                    why: Why::Refused(Refusal::NotAcpi),
                    tried: 1
                }),
                vec![skip(1, Name::Madt, MADT, Refusal::NotAcpi)]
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
            // A failing checksum, found by its own reader during the
            // reading: skipped the same way, and its reason kept.
            let refusal = if entry == 2 {
                AcpiError::Hpet {
                    at,
                    error: bismuth_timers::Error::Table(TableError::BadChecksum),
                }
            } else {
                AcpiError::Mcfg {
                    at,
                    error: bismuth_pci::Error::Table(TableError::BadChecksum),
                }
            };
            assert_eq!(
                kept(unsummed(at)),
                (
                    missing(with_skips(1)),
                    vec![Skip {
                        entry,
                        error: refusal
                    }]
                ),
                "{name:?}"
            );
            let why = refused_why(unsummed(at));
            assert_eq!(
                why,
                if entry == 2 {
                    (Some(refusal), None)
                } else {
                    (None, Some(refusal))
                }
            );
            // An unreadable header gives no reason of its kind: it may not
            // have been one.
            assert_eq!(refused_why(moved(entry, RESERVED_AT)), (None, None));
        }
    }

    /// Why the HPET table and the MCFG were not kept from `image`, when
    /// they were listed and refused.
    fn refused_why(image: Vec<u8>) -> (Option<AcpiError>, Option<AcpiError>) {
        let bytes = handoff_bytes(Some(ROOT));
        let handoff = Handoff::read(&bytes).expect("readable");
        let memory = Captured { handoff, image };
        let tables = read_tables(&memory.handoff, &memory, &mut |_| {}).expect("read");
        (why(&tables.hpet), why(&tables.mcfg))
    }

    /// The reason `optional` holds, if it was refused.
    fn why<T>(optional: &Optional<T>) -> Option<AcpiError> {
        match optional {
            Optional::Refused(error) => Some(*error),
            _ => None,
        }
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
        assert_eq!(
            more_skipped_line(u64::MAX).expect("a line").as_str(),
            "BISMUTH KERNEL ACPI SKIPPED 18446744073709551607 more"
        );
    }

    /// The lines [`SkipLines`] gives for `count` skips, entries 0 up, as
    /// the kernel prints them: each skip's line as it comes, then the count
    /// of the rest.
    fn skip_lines(count: u64) -> Vec<String> {
        let mut lines = SkipLines::new();
        let mut printed = Vec::new();
        for entry in 0..count {
            if let Some(line) = lines.line(&skip(entry, Name::Listed, 0xA_0000, Refusal::Uncovered))
            {
                printed.push(line.as_str().to_string());
            }
        }
        printed.extend(lines.more().map(|line| line.as_str().to_string()));
        printed
    }

    #[test]
    fn the_skip_lines_stop_at_eight_then_count_the_rest() {
        let line = |entry: u64| {
            format!(
                "BISMUTH KERNEL ACPI SKIPPED entry {entry}: the table at 0xa0000 is in memory \
                 the map does not cover"
            )
        };
        let first = |count: u64| (0..count).map(line).collect::<Vec<_>>();
        assert_eq!(SKIPS_SHOWN, 8);
        assert_eq!(skip_lines(0), Vec::<String>::new());
        assert_eq!(skip_lines(1), first(1));
        assert_eq!(skip_lines(8), first(8));
        let mut nine = first(8);
        nine.push("BISMUTH KERNEL ACPI SKIPPED 1 more".to_string());
        assert_eq!(skip_lines(9), nine);
        let mut many = first(8);
        many.push("BISMUTH KERNEL ACPI SKIPPED 9992 more".to_string());
        assert_eq!(skip_lines(10_000), many);
        // The count saturates rather than wrap.
        let mut lines = SkipLines {
            skipped: u64::MAX - 1,
        };
        let one = skip(0, Name::Listed, 0, Refusal::Uncovered);
        assert!(lines.line(&one).is_none());
        assert!(lines.line(&one).is_none());
        assert_eq!(
            lines.more().expect("a line").as_str(),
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
        // The only MADT listed, so the error names it as before.
        let no_good = |why| {
            Err(AcpiError::NoGoodMadt {
                at: MADT,
                why,
                tried: 1,
            })
        };
        let mut image = tables();
        let byte = image[(MADT - IMAGE) as usize + 24] ^ 0x01;
        put(&mut image, MADT + 24, &[byte]);
        let read = read_with(Some(ROOT), image);
        assert_eq!(read, no_good(Why::Table(TableError::BadChecksum)));
        // The line the `damaged-madt` scenario expects.
        assert_eq!(
            error_line(&read.unwrap_err()).as_str(),
            "BISMUTH KERNEL ACPI ERROR: the MADT at 0xf778000 fails its checksum"
        );
        // A length past ACPI memory is refused before the whole is read.
        let mut image = tables();
        put(&mut image, MADT + 4, &0x10_0000u32.to_le_bytes());
        let read = read_with(Some(ROOT), image);
        assert_eq!(read, no_good(Why::Refused(Refusal::NotAcpi)));
        assert_eq!(
            error_line(&read.unwrap_err()).as_str(),
            "BISMUTH KERNEL ACPI ERROR: the MADT at 0xf778000 is not in ACPI memory"
        );
        // An entry whose length is zero.
        let mut image = tables();
        put(&mut image, MADT + 45, &[0]);
        fix(&mut image, MADT, 120, 9);
        assert_eq!(
            read_with(Some(ROOT), image),
            no_good(Why::Table(TableError::EntryTooShort { offset: 44 }))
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
        let mcfg = tables.mcfg.accepted().expect("listed");
        assert_eq!(kept_at(&memory, &tables).1, Some(MCFG));
        // Its stated length, exactly, from its own header, already read by
        // its reader: what the walk is given.
        let bytes = mcfg.table().bytes();
        assert_eq!(bytes.len(), 60);
        assert_eq!(&bytes[..4], b"MCFG");
        assert_eq!(mcfg.allocations().count(), 1);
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
        assert_eq!(kept_at(&memory, &tables).1, Some(MCFG));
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
        let line = summary_line(&summary, 0);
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
        let line = summary_line(&summary_of(&madt(3, 0, &[&first])), 0);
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
            summary_line(&none, 0).as_str(),
            "BISMUTH KERNEL ACPI processors=0 more=0 lapic=0xfee00000 ioapics=0 \
             ioapic=none overrides=0 pic=1 x2nmis=0 listed=0 read=0 skipped=0 stack=0"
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

    /// Free pages of the image, between the FACP's page and the RSDT's,
    /// where copies of tables and a new table of tables are laid out.
    const FREE: u64 = 0x0F77_A000;
    /// Where [`listing`] puts its table of tables: the last free page.
    const LISTING: u64 = 0x0F77_C000;

    /// QEMU's tables with `extra` laid out at their addresses, and an XSDT
    /// listing `entries` in this order in place of QEMU's, which the root
    /// pointer names.
    fn listing(entries: &[u64], extra: &[(u64, Vec<u8>)]) -> Vec<u8> {
        let mut image = tables();
        for (at, bytes) in extra {
            put(&mut image, *at, bytes);
        }
        let mut list = vec![0u8; 36];
        list[..4].copy_from_slice(b"XSDT");
        for at in entries {
            list.extend_from_slice(&at.to_le_bytes());
        }
        let length = list.len() as u32;
        list[4..8].copy_from_slice(&length.to_le_bytes());
        put(&mut image, LISTING, &list);
        fix(&mut image, LISTING, list.len(), 9);
        put(&mut image, ROOT + 24, &LISTING.to_le_bytes());
        fix(&mut image, ROOT, 36, 32);
        image
    }

    /// The `length` bytes of QEMU's table at `at`.
    fn copy_of(at: u64, length: usize) -> Vec<u8> {
        tables()[(at - IMAGE) as usize..][..length].to_vec()
    }

    /// `bytes` with a byte past the header changed, so that only the
    /// checksum fails.
    fn unsummed_copy(mut bytes: Vec<u8>) -> Vec<u8> {
        bytes[36] ^= 0x01;
        bytes
    }

    /// `bytes` stating a length that runs out of ACPI memory from any of
    /// the free pages.
    fn overlong_copy(mut bytes: Vec<u8>) -> Vec<u8> {
        bytes[4..8].copy_from_slice(&0x10_0000u32.to_le_bytes());
        bytes
    }

    /// The tables QEMU's XSDT lists, the kept ones by kind.
    const QEMU_MADT: (u64, usize) = (MADT, 120);
    const QEMU_HPET: (u64, usize) = (HPET, 56);
    const QEMU_MCFG: (u64, usize) = (MCFG, 60);
    const WAET: u64 = 0x0F77_5000;
    const BGRT: u64 = 0x0F77_4000;

    #[test]
    fn a_damaged_first_madt_gives_way_to_a_good_second() {
        // A copy of the MADT failing its checksum, listed before it.
        let damaged = FREE;
        let image = listing(
            &[FACP, damaged, MADT, HPET, MCFG, WAET, BGRT],
            &[(damaged, unsummed_copy(copy_of(MADT, 120)))],
        );
        let (read, skips) = kept(image);
        let (summary, hpet, mcfg) = read.expect("the second MADT is read");
        assert_eq!(
            summary,
            Summary {
                listed: 7,
                read: 6,
                skipped: 1,
                ..QEMU
            }
        );
        assert_eq!((hpet, mcfg), (Some(HPET), Some(MCFG)));
        assert_eq!(
            skips,
            [Skip {
                entry: 1,
                error: AcpiError::Table {
                    name: Name::Madt,
                    at: damaged,
                    error: TableError::BadChecksum
                }
            }]
        );
    }

    #[test]
    fn a_damaged_first_hpet_table_or_mcfg_gives_way_to_a_good_second() {
        for (at, length) in [QEMU_HPET, QEMU_MCFG] {
            let damaged = FREE;
            let image = listing(
                &[FACP, MADT, damaged, HPET, MCFG, WAET, BGRT],
                &[(damaged, unsummed_copy(copy_of(at, length)))],
            );
            let (read, skips) = kept(image);
            let (summary, hpet, mcfg) = read.expect("read");
            assert_eq!((summary.read, summary.skipped), (6, 1), "{at:#x}");
            assert_eq!((hpet, mcfg), (Some(HPET), Some(MCFG)), "{at:#x}");
            assert_eq!(skips.len(), 1, "{at:#x}");
        }
    }

    /// One of the three kept kinds, for the tests of which copy is kept.
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Kind3 {
        Madt,
        Hpet,
        Mcfg,
    }

    impl Kind3 {
        /// QEMU's table of this kind: its address and length.
        fn original(self) -> (u64, usize) {
            match self {
                Kind3::Madt => QEMU_MADT,
                Kind3::Hpet => QEMU_HPET,
                Kind3::Mcfg => QEMU_MCFG,
            }
        }

        fn name(self) -> Name {
            match self {
                Kind3::Madt => Name::Madt,
                Kind3::Hpet => Name::Hpet,
                Kind3::Mcfg => Name::Mcfg,
            }
        }

        /// How its reader refuses a copy at `at` that fails its checksum.
        fn unsummed(self, at: u64) -> AcpiError {
            let error = TableError::BadChecksum;
            match self {
                Kind3::Madt => AcpiError::Table {
                    name: Name::Madt,
                    at,
                    error,
                },
                Kind3::Hpet => AcpiError::Hpet {
                    at,
                    error: bismuth_timers::Error::Table(error),
                },
                Kind3::Mcfg => AcpiError::Mcfg {
                    at,
                    error: bismuth_pci::Error::Table(error),
                },
            }
        }
    }

    /// A listed copy of a kept kind: its address, its bytes if it is laid
    /// out by the test (`None` for QEMU's own) and why it is refused, if it
    /// is.
    #[derive(Debug, Clone)]
    struct Listed {
        at: u64,
        bytes: Option<Vec<u8>>,
        refused: Option<AcpiError>,
    }

    /// Copies of `kind`: QEMU's own, one failing its checksum, one stating
    /// a length that runs out of ACPI memory, a second failing its
    /// checksum, and a good copy listed after the rest. The MADT's good
    /// copy says there are no legacy controllers.
    fn copies(kind: Kind3) -> [Listed; 5] {
        let (at, length) = kind.original();
        let original = copy_of(at, length);
        let mut later = original.clone();
        if kind == Kind3::Madt {
            later[40] = 0;
            // The checksum set again over the changed byte.
            later[9] = 0;
            let sum = later.iter().fold(0u8, |s, b| s.wrapping_add(*b));
            later[9] = sum.wrapping_neg();
        }
        let at_free = |n: u64| FREE + 0x200 * n;
        [
            Listed {
                at,
                bytes: None,
                refused: None,
            },
            Listed {
                at: at_free(0),
                bytes: Some(unsummed_copy(original.clone())),
                refused: Some(kind.unsummed(at_free(0))),
            },
            Listed {
                at: at_free(1),
                bytes: Some(overlong_copy(original.clone())),
                refused: Some(AcpiError::Refused {
                    name: kind.name(),
                    at: at_free(1),
                    refusal: Refusal::NotAcpi,
                }),
            },
            Listed {
                at: at_free(2),
                bytes: Some(unsummed_copy(original)),
                refused: Some(kind.unsummed(at_free(2))),
            },
            Listed {
                at: at_free(3),
                bytes: Some(later),
                refused: None,
            },
        ]
    }

    /// Every order of `items`.
    fn orders<T: Clone>(items: &[T]) -> Vec<Vec<T>> {
        if items.is_empty() {
            return vec![vec![]];
        }
        let mut all = Vec::new();
        for (i, first) in items.iter().enumerate() {
            let mut rest = items.to_vec();
            rest.remove(i);
            for mut order in orders(&rest) {
                order.insert(0, first.clone());
                all.push(order);
            }
        }
        all
    }

    /// What the reading gives with `copies` of `kind` listed in this order,
    /// FACP, WAET and BGRT between them, one of the other two kept kinds
    /// before them and the other after: the result, with the kept tables as
    /// addresses (the MADT's found from where its bytes lie), and the skips.
    fn read_copies(
        kind: Kind3,
        copies: &[Listed],
    ) -> (Result<[Option<u64>; 3], AcpiError>, Vec<Skip>, Summary) {
        let others: Vec<Kind3> = [Kind3::Madt, Kind3::Hpet, Kind3::Mcfg]
            .into_iter()
            .filter(|&k| k != kind)
            .collect();
        let between = [FACP, WAET, BGRT];
        let mut entries = vec![others[0].original().0];
        for (n, copy) in copies.iter().enumerate() {
            entries.push(between[n % 3]);
            entries.push(copy.at);
        }
        entries.push(others[1].original().0);
        let extra: Vec<(u64, Vec<u8>)> = copies
            .iter()
            .filter_map(|c| c.bytes.clone().map(|b| (c.at, b)))
            .collect();
        let image = listing(&entries, &extra);
        let bytes = handoff_bytes(Some(ROOT));
        let handoff = Handoff::read(&bytes).expect("readable");
        let memory = Captured { handoff, image };
        let mut skips = Vec::new();
        let mut summary = QEMU;
        let read =
            read_tables(&memory.handoff, &memory, &mut |skip| skips.push(skip)).map(|tables| {
                summary = tables.summary;
                let madt = at_in(&memory, tables.madt.table().bytes());
                let (hpet, mcfg) = kept_at(&memory, &tables);
                [Some(madt), hpet, mcfg]
            });
        (read, skips, summary)
    }

    /// The index of `kind` among the kept tables [`read_copies`] gives.
    fn slot(kind: Kind3) -> usize {
        match kind {
            Kind3::Madt => 0,
            Kind3::Hpet => 1,
            Kind3::Mcfg => 2,
        }
    }

    /// What [`read_copies`] should give for `copies` of `kind`: the first
    /// good copy kept, every copy before it skipped with its reason, the
    /// later ones only read; with no good copy, every copy skipped and, for
    /// the MADT, the error naming the last and how many were tried.
    fn expected(
        kind: Kind3,
        copies: &[Listed],
    ) -> (Result<[Option<u64>; 3], AcpiError>, Vec<Skip>) {
        let good = copies.iter().position(|c| c.refused.is_none());
        let passed = &copies[..good.unwrap_or(copies.len())];
        // The copies are entries 2, 4, 6, ... after the other kind first
        // and a table between each.
        let skips: Vec<Skip> = copies
            .iter()
            .enumerate()
            .take(passed.len())
            .map(|(n, c)| Skip {
                entry: 2 + 2 * n as u64,
                error: c.refused.expect("a damaged copy"),
            })
            .collect();
        let mut kept = [Some(MADT), Some(HPET), Some(MCFG)];
        kept[slot(kind)] = good.map(|g| copies[g].at);
        let result = match (kind, good) {
            (Kind3::Madt, None) => {
                let last = passed.last().and_then(|c| c.refused).expect("a copy");
                Err(no_good_madt(last, passed.len() as u64))
            }
            _ => Ok(kept),
        };
        (result, skips)
    }

    #[test]
    fn the_first_copy_its_reader_accepts_is_kept_whatever_the_order() {
        for kind in [Kind3::Madt, Kind3::Hpet, Kind3::Mcfg] {
            let [good, unsummed, overlong, unsummed_again, later] = copies(kind);
            for set in [
                // A damaged first copy and a good second, by either damage.
                vec![unsummed.clone(), good.clone()],
                vec![overlong.clone(), good.clone()],
                // Two damaged and a good third.
                vec![unsummed.clone(), overlong.clone(), good.clone()],
                // All damaged.
                vec![unsummed.clone()],
                vec![unsummed.clone(), overlong.clone()],
                vec![unsummed.clone(), overlong.clone(), unsummed_again.clone()],
                // Two good among damaged ones.
                vec![
                    unsummed.clone(),
                    good.clone(),
                    overlong.clone(),
                    later.clone(),
                ],
            ] {
                for order in orders(&set) {
                    let (read, skips, summary) = read_copies(kind, &order);
                    let (want, want_skips) = expected(kind, &order);
                    let at: Vec<u64> = order.iter().map(|c| c.at).collect();
                    assert_eq!((&read, &skips), (&want, &want_skips), "{kind:?} {at:#x?}");
                    if read.is_ok() {
                        let listed = 2 + 2 * order.len() as u64;
                        let skipped = want_skips.len() as u64;
                        assert_eq!(
                            (summary.listed, summary.read, summary.skipped),
                            (listed, listed - skipped, skipped),
                            "{kind:?} {at:#x?}"
                        );
                        // The summary is of the MADT kept: the later good
                        // copy has no legacy controllers.
                        let first_good = order.iter().find(|c| c.refused.is_none());
                        let later_madt =
                            kind == Kind3::Madt && first_good.is_some_and(|c| c.at != MADT);
                        assert_eq!(summary.legacy, !later_madt, "{kind:?} {at:#x?}");
                    }
                }
            }
        }
    }

    #[test]
    fn a_kind_with_every_copy_refused_keeps_the_last_reason() {
        for kind in [Kind3::Hpet, Kind3::Mcfg] {
            let [_, unsummed, overlong, ..] = copies(kind);
            for order in orders(&[unsummed.clone(), overlong.clone()]) {
                let last = order[1].refused;
                let entries: Vec<u64> = [FACP, MADT, order[0].at, WAET, order[1].at, HPET, MCFG]
                    .into_iter()
                    .filter(|&at| at != kind.original().0)
                    .collect();
                let extra: Vec<(u64, Vec<u8>)> = order
                    .iter()
                    .map(|c| (c.at, c.bytes.clone().expect("laid out")))
                    .collect();
                let want = if kind == Kind3::Hpet {
                    (last, None)
                } else {
                    (None, last)
                };
                assert_eq!(refused_why(listing(&entries, &extra)), want, "{kind:?}");
            }
        }
        // Past the skip lines' limit: nine unreadable tables before a
        // refused MCFG, whose skip line is not printed; its reason is kept.
        let mut entries = vec![MADT, HPET];
        entries.extend((0..9).map(|n| 0xA_0000 + n));
        entries.push(FREE);
        let image = listing(&entries, &[(FREE, unsummed_copy(copy_of(MCFG, 60)))]);
        let bytes = handoff_bytes(Some(ROOT));
        let handoff = Handoff::read(&bytes).expect("readable");
        let memory = Captured { handoff, image };
        let mut lines = SkipLines::new();
        let mut printed = Vec::new();
        let tables = read_tables(&memory.handoff, &memory, &mut |skip| {
            printed.extend(lines.line(&skip).map(|line| line.as_str().to_string()));
        })
        .expect("read");
        assert_eq!(printed.len(), 8);
        assert!(printed.iter().all(|line| !line.contains("MCFG")));
        assert_eq!(
            lines.more().expect("a line").as_str(),
            "BISMUTH KERNEL ACPI SKIPPED 2 more"
        );
        assert_eq!(why(&tables.mcfg), Some(Kind3::Mcfg.unsummed(FREE)));
    }

    #[test]
    fn every_madt_refused_is_an_error_saying_how_many() {
        let [_, unsummed, overlong, unsummed_again, _] = copies(Kind3::Madt);
        let (read, skips, _) = read_copies(Kind3::Madt, &[unsummed, overlong, unsummed_again]);
        assert_eq!(skips.len(), 3);
        let error = read.expect_err("no MADT");
        assert_eq!(
            error_line(&error).as_str(),
            "BISMUTH KERNEL ACPI ERROR: the MADT at 0xf77a400 fails its checksum; MADTs \
             tried: 3"
        );
        assert_eq!(
            error_line(&AcpiError::NoGoodMadt {
                at: FREE,
                why: Why::Refused(Refusal::NotAcpi),
                tried: 2
            })
            .as_str(),
            "BISMUTH KERNEL ACPI ERROR: the MADT at 0xf77a000 is not in ACPI memory; MADTs \
             tried: 2"
        );
        // The only other errors pass through as they are.
        assert_eq!(no_good_madt(AcpiError::NoRoot, 1), AcpiError::NoRoot);
    }

    #[test]
    fn the_readers_refusals_read_as_reasons() {
        let text = |error: AcpiError| error_line(&error).as_str().to_string();
        let at = 0xF77_6000;
        for (error, reason) in [
            (
                bismuth_pci::Error::Table(TableError::BadChecksum),
                "fails its checksum",
            ),
            (bismuth_pci::Error::BadSignature, "has the wrong signature"),
            (
                bismuth_pci::Error::Truncated,
                "is shorter than its reserved bytes",
            ),
            (
                bismuth_pci::Error::PartialEntry,
                "is not a whole number of entries",
            ),
            (
                bismuth_pci::Error::BusOutOfRange,
                "is refused by the reader",
            ),
        ] {
            assert_eq!(
                text(AcpiError::Mcfg { at, error }),
                format!("BISMUTH KERNEL ACPI ERROR: the MCFG at 0xf776000 {reason}")
            );
        }
        for (error, reason) in [
            (
                bismuth_timers::Error::Table(TableError::LengthPastEnd),
                "states a length past its bytes",
            ),
            (
                bismuth_timers::Error::BadSignature,
                "has the wrong signature",
            ),
            (
                bismuth_timers::Error::Truncated,
                "is shorter than its 56 bytes",
            ),
            (
                bismuth_timers::Error::BaseNotInMemory,
                "puts the registers outside memory",
            ),
            (
                bismuth_timers::Error::ZeroPeriod,
                "is refused by the reader",
            ),
        ] {
            assert_eq!(
                text(AcpiError::Hpet { at, error }),
                format!("BISMUTH KERNEL ACPI ERROR: the HPET table at 0xf776000 {reason}")
            );
        }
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
