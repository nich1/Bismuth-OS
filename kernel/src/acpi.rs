//! What the kernel reads of the ACPI tables, and what it prints of them:
//! from the root pointer the hand-off names, the table of tables (the XSDT
//! when the root pointer has one, else the RSDT), then the interrupt
//! controller table (MADT) it lists. Every byte of the tables is parsed by
//! the `bismuth-acpi` library; this file decides which bytes may be read,
//! in what order, and what the line says (`docs/kernel.md`, "The ACPI
//! tables").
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
    /// A table the table of tables lists, while its header is read to find
    /// the MADT.
    Listed,
    /// The interrupt controller table.
    Madt,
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
    /// The table of tables `name` at `at` lists no MADT.
    NoMadt {
        /// Which table of tables.
        name: Name,
        /// Its physical address.
        at: u64,
    },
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
}

/// Counts what `madt` lists. A processor is a local APIC entry, or an
/// x2APIC entry whose ID no local APIC entry has (section 5.2.12.12: IDs
/// from 255 up need the x2APIC form, and firmware may list a processor in
/// both); a disabled one counts as one more only if the table is revision
/// 5 or later and it is online capable.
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
    };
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
            Entry::LocalApic { flags, .. } => count(&mut summary, flags),
            Entry::LocalX2Apic {
                x2apic_id, flags, ..
            } => {
                let listed = madt.entries().any(|other| {
                    matches!(other, Entry::LocalApic { apic_id, .. }
                        if u32::from(apic_id) == x2apic_id)
                });
                if !listed {
                    count(&mut summary, flags);
                }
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

/// Reads the root pointer `handoff` names, the table of tables it names
/// and the MADT that lists, through `memory`, and counts what the MADT
/// lists. Each table is read in two steps: its header, whose length says
/// how many bytes the whole table takes, then exactly that many, which go
/// to the reader; the root pointer in up to three, as
/// [`Rsdp::length`] asks. The first table the table of tables lists with
/// the MADT's signature is the MADT. The kernel calls [`read_tables`],
/// which this is the summary of; the tests call this.
#[cfg(test)]
pub fn read<M: Memory>(handoff: &Handoff, memory: &M) -> Result<Summary, AcpiError> {
    read_tables(handoff, memory).map(|tables| tables.summary)
}

/// The HPET table's signature (IA-PC HPET Specification 1.0a, section
/// 3.2.4).
const HPET_SIGNATURE: [u8; 4] = *b"HPET";

/// What the kernel keeps of the ACPI tables: the MADT's summary, the MADT
/// itself, and the HPET table's address and bytes if one is listed.
#[derive(Debug, Clone, Copy)]
pub struct Tables<'a> {
    /// What [`summarize`] counts.
    pub summary: Summary,
    /// The MADT, checked.
    pub madt: Madt<'a>,
    /// The first HPET table listed, its physical address and its bytes,
    /// exactly its stated length; the `bismuth-timers` library reads it.
    pub hpet: Option<(u64, &'a [u8])>,
}

/// As [`read`], but every listed table's header is read, past the MADT
/// too, so that the first HPET table is found wherever it is listed; the
/// MADT and the HPET table are read whole. A listed table that may not be
/// read stops the reading, wherever it is listed.
pub fn read_tables<'m, M: Memory>(
    handoff: &Handoff,
    memory: &'m M,
) -> Result<Tables<'m>, AcpiError> {
    let (name, list_at, list) = table_list(handoff, memory)?;
    let mut madt = None;
    let mut hpet = None;
    for address in list.addresses() {
        let signature = header(memory, Name::Listed, address)?.signature;
        if signature == MADT_SIGNATURE && madt.is_none() {
            let read = Madt::read(table(memory, Name::Madt, address)?)
                .map_err(|error| table_error(Name::Madt, address, error))?;
            madt = Some(read);
        } else if signature == HPET_SIGNATURE && hpet.is_none() {
            hpet = Some((address, table(memory, Name::Listed, address)?));
        }
    }
    let madt = madt.ok_or(AcpiError::NoMadt { name, at: list_at })?;
    Ok(Tables {
        summary: summarize(&madt),
        madt,
        hpet,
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

/// The first table with `signature` that the table of tables lists, read
/// whole (exactly its stated length) and named `name` if that fails, with
/// its physical address; `None` if none is listed. The same reads as
/// [`read_tables`] begins with, in the same order: the root pointer, the
/// table of tables, then each listed table's header, but only until one
/// has the signature, so a listed table that may not be read before it
/// stops the search. The bytes are not checked beyond the header: the
/// caller's reader checks the table.
pub fn find<'m, M: Memory>(
    handoff: &Handoff,
    memory: &'m M,
    signature: [u8; 4],
    name: Name,
) -> Result<Option<(u64, &'m [u8])>, AcpiError> {
    let (_, _, list) = table_list(handoff, memory)?;
    for address in list.addresses() {
        if header(memory, Name::Listed, address)?.signature == signature {
            return Ok(Some((address, table(memory, name, address)?)));
        }
    }
    Ok(None)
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
/// ioapic=<address or none> overrides=<n> pic=<0 or 1>`.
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
        .push(if summary.legacy { "1" } else { "0" });
    line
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
        | AcpiError::NoMadt { name, at } => (name, at),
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
        AcpiError::NoMadt { .. } => {
            line.push("lists no MADT");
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

    /// What QEMU's MADT lists (`acpi/src/tests.rs` reads it entry by entry).
    const QEMU: Summary = Summary {
        processors: 1,
        more: 0,
        local: 0xFEE0_0000,
        io: 1,
        first_io: Some(0xFEC0_0000),
        overrides: 5,
        legacy: true,
    };

    #[test]
    fn qemus_tables_give_its_line() {
        let summary = read_with(Some(ROOT), tables()).expect("read");
        assert_eq!(summary, QEMU);
        assert_eq!(
            summary_line(&summary).as_str(),
            "BISMUTH KERNEL ACPI processors=1 more=0 lapic=0xfee00000 ioapics=1 \
             ioapic=0xfec00000 overrides=5 pic=1"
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
        let tables = read_tables(&memory.handoff, &memory).expect("read");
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
        let tables = read_tables(&memory.handoff, &memory).expect("read");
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

    #[test]
    fn a_listed_table_out_of_acpi_memory_is_refused() {
        // The XSDT's first entry, the FACP, moved to usable memory.
        let mut image = tables();
        put(&mut image, XSDT + 36, &0x1000u64.to_le_bytes());
        fix(&mut image, XSDT, 84, 9);
        assert_eq!(
            read_with(Some(ROOT), image),
            refused(Name::Listed, 0x1000, Refusal::NotAcpi)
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
                at: XSDT
            })
        );
    }

    /// Where QEMU's MCFG lies (`acpi/tests/data/qemu-q35.md`), the fourth
    /// table the XSDT lists, after the FACP, the MADT and the HPET.
    const MCFG: u64 = 0x0F77_6000;

    fn find_with(root: Option<u64>, image: Vec<u8>, signature: [u8; 4]) -> FoundTable {
        let bytes = handoff_bytes(root);
        let handoff = Handoff::read(&bytes).expect("readable");
        let memory = Captured { handoff, image };
        find(&memory.handoff, &memory, signature, Name::Mcfg)
            .map(|found| found.map(|(at, bytes)| (at, bytes.to_vec())))
    }

    type FoundTable = Result<Option<(u64, Vec<u8>)>, AcpiError>;

    #[test]
    fn the_mcfg_is_found_whole_after_the_tables_listed_before_it() {
        let (at, bytes) = find_with(Some(ROOT), tables(), *b"MCFG")
            .expect("read")
            .expect("listed");
        assert_eq!(at, MCFG);
        // Its stated length, exactly, from its own header.
        assert_eq!(bytes.len(), 60);
        assert_eq!(&bytes[..4], b"MCFG");
        // Through the RSDT the same: the revision 0 root pointer.
        let mut image = tables();
        let mut rsdp = [0u8; 20];
        rsdp[..8].copy_from_slice(b"RSD PTR ");
        rsdp[16..20].copy_from_slice(&(RSDT as u32).to_le_bytes());
        put(&mut image, 0x0F77_E000, &rsdp);
        fix(&mut image, 0x0F77_E000, 20, 8);
        let found = find_with(Some(0x0F77_E000), image, *b"MCFG").expect("read");
        assert_eq!(found.map(|(at, _)| at), Some(MCFG));
    }

    #[test]
    fn a_table_not_listed_is_none_not_an_error() {
        assert_eq!(find_with(Some(ROOT), tables(), *b"XXXX"), Ok(None));
        // The MCFG's signature changed: the XSDT lists none.
        let mut image = tables();
        put(&mut image, MCFG + 3, b"X");
        assert_eq!(find_with(Some(ROOT), image, *b"MCFG"), Ok(None));
    }

    #[test]
    fn the_search_for_a_table_stops_at_what_may_not_be_read() {
        assert_eq!(find_with(None, tables(), *b"MCFG"), Err(AcpiError::NoRoot));
        // The HPET, listed before the MCFG, moved to usable memory.
        let mut image = tables();
        put(&mut image, XSDT + 52, &0x1000u64.to_le_bytes());
        fix(&mut image, XSDT, 84, 9);
        assert_eq!(
            find_with(Some(ROOT), image, *b"MCFG"),
            Err(AcpiError::Refused {
                name: Name::Listed,
                at: 0x1000,
                refusal: Refusal::NotAcpi
            })
        );
        // The MCFG's own length running out of ACPI memory: named as the
        // MCFG, refused before the whole is read.
        let mut image = tables();
        put(&mut image, MCFG + 4, &0x10_0000u32.to_le_bytes());
        assert_eq!(
            find_with(Some(ROOT), image, *b"MCFG"),
            Err(AcpiError::Refused {
                name: Name::Mcfg,
                at: MCFG,
                refusal: Refusal::NotAcpi
            })
        );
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
             ioapic=none overrides=0 pic=1"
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
                at: RSDT
            }),
            "BISMUTH KERNEL ACPI ERROR: the RSDT at 0xf77d074 lists no MADT"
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
