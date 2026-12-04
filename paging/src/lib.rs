//! Builds x86-64 4-level page tables ("address tables"): maps a range of
//! virtual addresses to a range of physical addresses, 4 KiB at a time
//! ([`map`]) or 2 MiB at a time ([`map_large`]). 4 KiB pages can also be
//! mapped uncached, for a device's registers ([`map_with_caching`]); every
//! other mapping is write-back. Looking an address up ([`translate`],
//! [`translate_caching`]) reads tables the way the processor does.
//!
//! The library holds no memory of its own. The caller lends it page-sized
//! frames and access to them through [`PhysicalMemory`], and names the
//! top-level table. 1 GiB pages, unmapping, changing permissions, caching
//! other than write-back and uncached (write-combining among it, which
//! needs the page attribute table reprogrammed), and 5-level paging are
//! not supported.
//!
//! The table and entry layouts come from the Intel 64 and IA-32 Architectures
//! Software Developer's Manual (SDM), volume 3A, chapter 4 "Paging", section
//! "4-Level Paging and 5-Level Paging" and its entry-format tables, and match
//! the AMD64 Architecture Programmer's Manual volume 2, chapter 5 "Page
//! Translation and Protection", section "Long-Mode Page Translation".
//!
//! The no-execute bit only takes effect once the processor has it turned on
//! (`IA32_EFER.NXE`); before that the processor treats it as a reserved bit.
//! Turning it on is the caller's job.

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]
#![deny(
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unreachable,
    clippy::todo,
    clippy::unimplemented,
    clippy::panic_in_result_fn,
    clippy::unwrap_in_result,
    clippy::string_slice,
    clippy::fallible_impl_from
)]

#[cfg(test)]
mod tests;

/// The size of a page, a frame and a table, in bytes.
pub const PAGE_SIZE: u64 = 4096;
/// The size of a large page, which one directory entry maps: 2 MiB.
pub const LARGE_PAGE_SIZE: u64 = 0x20_0000;

/// The memory the tables live in, as the caller provides it.
pub trait PhysicalMemory {
    /// Hands out the physical address of an unused 4 KiB-aligned frame below
    /// 2^52, or `None` if there are none left. Its contents do not matter:
    /// [`map`], [`map_with_caching`] and [`map_large`] zero every frame they
    /// are given before using it as a table.
    fn allocate_frame(&mut self) -> Option<u64>;

    /// The 512 entries of the table at physical address `address`. [`map`]
    /// and [`map_large`] also ask for tables that existing entries point
    /// to; [`translate`] asks for any table an entry on its way points to,
    /// and only reads. [`translate`] never asks for a frame, so a reader of
    /// tables that may not change them can hand out none.
    fn table(&mut self, address: u64) -> &mut [u64; 512];
}

/// What a mapped page allows besides reading, which is always allowed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Permissions {
    /// The page may be written.
    pub write: bool,
    /// Instructions may be fetched from the page.
    pub execute: bool,
}

/// Why [`map`] or [`map_large`] refused or stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// The virtual address, physical address or length is not a multiple of
    /// the page size: 4 KiB for [`map`], 2 MiB for [`map_large`].
    Unaligned,
    /// The length is zero.
    Empty,
    /// The virtual range does not lie wholly inside one canonical half of
    /// the 48-bit address range, or it wraps past the top.
    NonCanonical,
    /// The physical range reaches beyond 2^52, the architectural limit.
    PhysicalTooLarge,
    /// The page at this virtual address is already mapped: for
    /// [`map_large`], its directory entry already maps a 2 MiB page.
    AlreadyMapped(u64),
    /// On the way down to the page at this virtual address, an entry maps a
    /// large page (its page-size bit is set), so the page cannot be mapped
    /// separately.
    LargePage(u64),
    /// [`map_large`] only: the directory entry for the 2 MiB at this virtual
    /// address points to a table, which may map 4 KiB pages there, so it
    /// cannot become a 2 MiB page. The table is refused even if empty.
    TableInTheWay(u64),
    /// [`PhysicalMemory::allocate_frame`] had no frames left.
    OutOfFrames,
}

/// Maps the `length` bytes starting at virtual address `virtual_start` to
/// the same number of bytes starting at physical address `physical_start`,
/// under the top-level table at physical address `root`.
///
/// Every page gets the same permissions and is never accessible from user
/// mode. Tables that already exist are reused, and their entries are left
/// as they are, so tables made elsewhere with stricter upper-level entries
/// would also limit the new pages; missing tables are taken from `memory`
/// and zeroed.
///
/// The arguments are checked first, in the order of the [`Error`] variants,
/// and a bad argument changes nothing. After that the pages are mapped in
/// order, and an error stops the mapping at the page it names (for
/// [`Error::OutOfFrames`], the first page not mapped): the pages before it
/// stay mapped, it and the pages after it are left as they were, and tables
/// taken from `memory` on the way stay in place, possibly empty. Frames are
/// never given back.
pub fn map(
    memory: &mut impl PhysicalMemory,
    root: u64,
    virtual_start: u64,
    physical_start: u64,
    length: u64,
    permissions: Permissions,
) -> Result<(), Error> {
    map_with_caching(
        memory,
        root,
        virtual_start,
        physical_start,
        length,
        permissions,
        Caching::WriteBack,
    )
}

/// Why [`map_user_page`] refused a mapping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UserError {
    /// Page zero or outside the canonical lower half.
    OutsideUser,
    /// A page cannot be both writable and executable.
    WritableCode,
    /// A parent would have to grant more access than it does now.
    RestrictedParent,
    /// A rule shared with the supervisor mapper.
    Mapping(Error),
}

/// Map one 4 KiB write-back page in a private, inactive address space.
/// The caller owns the page and all lower-half tables, keeps page frames
/// distinct from tables and other mappings, and enables NX before use.
/// Never promote a supervisor entry or widen a parent's permissions.
/// As with [`map`], failure can leave empty tables. Discard the unfinished
/// root and reclaim its frames before making it visible to a program.
pub fn map_user_page(
    memory: &mut impl PhysicalMemory,
    root: u64,
    page: u64,
    physical: u64,
    permissions: Permissions,
) -> Result<(), UserError> {
    if !(PAGE_SIZE..1 << 47).contains(&page) {
        return Err(UserError::OutsideUser);
    }
    if permissions.write && permissions.execute {
        return Err(UserError::WritableCode);
    }
    check_arguments(page, physical, PAGE_SIZE, PAGE_SIZE).map_err(UserError::Mapping)?;
    let mut table = root;
    for shift in [39, 30, 21] {
        let current = *entry(memory.table(table), page, shift);
        table = if current & PRESENT == 0 {
            let frame = memory
                .allocate_frame()
                .ok_or(UserError::Mapping(Error::OutOfFrames))?;
            *memory.table(frame) = [0; 512];
            *entry(memory.table(table), page, shift) =
                PRESENT | WRITABLE | USER | (frame & ADDRESS);
            frame
        } else if current & PAGE_SIZE_BIT != 0 {
            return Err(UserError::Mapping(Error::LargePage(page)));
        } else if current & USER == 0
            || (permissions.write && current & WRITABLE == 0)
            || (permissions.execute && current & NO_EXECUTE != 0)
        {
            return Err(UserError::RestrictedParent);
        } else {
            current & ADDRESS
        };
    }
    let leaf = entry(memory.table(table), page, 12);
    if *leaf & PRESENT != 0 {
        return Err(UserError::Mapping(Error::AlreadyMapped(page)));
    }
    *leaf = physical | USER | leaf_flags(permissions);
    Ok(())
}

/// How the processor may cache a 4 KiB page that [`map_with_caching`]
/// maps, through the page entry's write-through (PWT, bit 3), cache-disable
/// (PCD, bit 4) and PAT (bit 7) bits (SDM vol. 3A ch. 4, the table "Format
/// of a Page-Table Entry that Maps a 4-KByte Page"). The three bits pick
/// one of the eight entries of the page attribute table, `IA32_PAT`, as
/// PAT × 4 + PCD × 2 + PWT (SDM vol. 3A, chapter "Memory Cache Control",
/// "Selecting a Memory Type from the PAT"); the memory type is what that
/// entry holds, combined with the memory-type range registers. The library
/// never sets PAT, so it reaches only the first four entries, and writes
/// only two choices.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Caching {
    /// No caching bit: PAT entry 0, write-back as the processor starts.
    /// What [`map`] and [`map_large`] write, for memory.
    WriteBack,
    /// Write-through and cache-disable both set: PAT entry 3, uncached (UC)
    /// as the processor starts, for a device's registers. A page whose PAT
    /// entry is UC is uncached whatever the range registers say ("Memory
    /// Cache Control", the table of effective memory types for a PAT and
    /// an MTRR type). That the firmware left entry 3 as it was is the
    /// caller's to check.
    Uncached,
}

/// [`map`] with the caching `caching` in every page entry, in place of the
/// write-back `map` writes. Every other rule is `map`'s: the same checks in
/// the same order, the same refusals, and upper-level entries written
/// exactly as `map` writes them, with no caching bit, since theirs say how
/// the tables themselves are read.
pub fn map_with_caching(
    memory: &mut impl PhysicalMemory,
    root: u64,
    virtual_start: u64,
    physical_start: u64,
    length: u64,
    permissions: Permissions,
    caching: Caching,
) -> Result<(), Error> {
    check_arguments(virtual_start, physical_start, length, PAGE_SIZE)?;
    let flags = leaf_flags(permissions) | caching_bits(caching);
    // Neither sum below can overflow: both ranges were checked above.
    for offset in (0..length).step_by(PAGE_SIZE as usize) {
        let page = virtual_start.wrapping_add(offset);
        let table = descend(memory, root, page, &[39, 30, 21])?;
        let leaf = entry(memory.table(table), page, 12);
        if *leaf & PRESENT != 0 {
            return Err(Error::AlreadyMapped(page));
        }
        *leaf = flags | physical_start.wrapping_add(offset);
    }
    Ok(())
}

/// Maps the `length` bytes starting at virtual address `virtual_start` to
/// the same number of bytes starting at physical address `physical_start`
/// with 2 MiB pages, under the top-level table at physical address `root`.
///
/// The same as [`map`] in every other way, with 2 MiB in place of 4 KiB:
/// all three arguments must be multiples of 2 MiB, and an address that is
/// not is refused, never rounded; every page gets the same permissions and
/// is never accessible from user mode; tables that exist are reused and
/// missing ones taken from `memory` and zeroed, down to the directory; the
/// arguments are checked first, in the order of the [`Error`] variants, and
/// a bad argument changes nothing; after that the 2 MiB pages are mapped in
/// order, and an error stops at the page it names, with the same rules for
/// what stays.
///
/// A directory entry that is already present is never replaced: one that
/// maps a 2 MiB page gives [`Error::AlreadyMapped`], one that points to a
/// table gives [`Error::TableInTheWay`], and a directory-pointer entry that
/// maps a 1 GiB page on the way gives [`Error::LargePage`].
///
/// The entry is a directory entry with its page-size bit set (SDM vol. 3A
/// ch. 4, the table "Format of a Page-Directory Entry that Maps a 2-MByte
/// Page"): the address in bits 51:21, bit 12 (PAT) and the reserved bits
/// 20:13 clear, so the page's memory type is the one PAT entry 0 and the
/// MTRRs give, as for the 4 KiB pages [`map`] writes.
pub fn map_large(
    memory: &mut impl PhysicalMemory,
    root: u64,
    virtual_start: u64,
    physical_start: u64,
    length: u64,
    permissions: Permissions,
) -> Result<(), Error> {
    check_arguments(virtual_start, physical_start, length, LARGE_PAGE_SIZE)?;
    let flags = leaf_flags(permissions) | PAGE_SIZE_BIT;
    // Neither sum below can overflow: both ranges were checked above.
    for offset in (0..length).step_by(LARGE_PAGE_SIZE as usize) {
        let page = virtual_start.wrapping_add(offset);
        let directory = descend(memory, root, page, &[39, 30])?;
        let slot = entry(memory.table(directory), page, 21);
        if *slot & PRESENT != 0 {
            return Err(if *slot & PAGE_SIZE_BIT != 0 {
                Error::AlreadyMapped(page)
            } else {
                Error::TableInTheWay(page)
            });
        }
        // 2 MiB-aligned and below 2^52, so it holds no bit below 21 and
        // none above 51.
        *slot = flags | physical_start.wrapping_add(offset);
    }
    Ok(())
}

/// The checks every mapping starts with, in the order of the [`Error`]
/// variants, for pages of `size` bytes, a power of two.
fn check_arguments(
    virtual_start: u64,
    physical_start: u64,
    length: u64,
    size: u64,
) -> Result<(), Error> {
    if !virtual_start.is_multiple_of(size)
        || !physical_start.is_multiple_of(size)
        || !length.is_multiple_of(size)
    {
        return Err(Error::Unaligned);
    }
    let Some(last_offset) = length.checked_sub(1) else {
        return Err(Error::Empty);
    };
    match virtual_start.checked_add(last_offset) {
        Some(last) if half(virtual_start).is_some() && half(virtual_start) == half(last) => {}
        _ => return Err(Error::NonCanonical),
    }
    match physical_start.checked_add(length) {
        Some(end) if end <= PHYSICAL_LIMIT => Ok(()),
        _ => Err(Error::PhysicalTooLarge),
    }
}

/// The bits of a page entry, of either size, that give `permissions`.
fn leaf_flags(permissions: Permissions) -> u64 {
    let mut flags = PRESENT;
    if permissions.write {
        flags |= WRITABLE;
    }
    if !permissions.execute {
        flags |= NO_EXECUTE;
    }
    flags
}

/// The bits of a 4 KiB page entry that give `caching`.
fn caching_bits(caching: Caching) -> u64 {
    match caching {
        Caching::WriteBack => 0,
        Caching::Uncached => WRITE_THROUGH | CACHE_DISABLE,
    }
}

/// Follows the entries for `page` from the table at `root` through the
/// levels whose index starts at each of `shifts`, taking a zeroed table from
/// `memory` for each missing one, and returns the physical address of the
/// table the last entry leads to. An entry with its page-size bit set on
/// the way gives [`Error::LargePage`].
fn descend(
    memory: &mut impl PhysicalMemory,
    root: u64,
    page: u64,
    shifts: &[u32],
) -> Result<u64, Error> {
    let mut table = root;
    for &shift in shifts {
        let current = *entry(memory.table(table), page, shift);
        table = if current & PRESENT == 0 {
            let frame = memory.allocate_frame().ok_or(Error::OutOfFrames)?;
            *memory.table(frame) = [0; 512];
            *entry(memory.table(table), page, shift) = PRESENT | WRITABLE | (frame & ADDRESS);
            frame
        } else if current & PAGE_SIZE_BIT != 0 {
            return Err(Error::LargePage(page));
        } else {
            current & ADDRESS
        };
    }
    Ok(table)
}

/// Looks up virtual address `address` under the top-level table at physical
/// address `root` the way the processor does, and returns the physical
/// address it reaches and what the page allows, or `None` if it is not
/// mapped: an entry on the way is not present, the address is not
/// canonical, or a top-level entry has its page-size bit set (reserved
/// there).
///
/// It follows 2 MiB pages, which [`map_large`] writes, and 1 GiB pages,
/// which nothing here writes. The levels combine as in SDM
/// vol. 3A ch. 4, section "Access Rights": a page may be written only if
/// every entry on the way allows writes, and run only if none has the
/// execute-disable bit set. Only the present, read/write, page-size,
/// execute-disable and address bits are read; user-mode and caching bits,
/// and the accessed and dirty bits the processor sets, are ignored. Bit 63
/// is read as execute-disable, which is what it means to the processor
/// only while `IA32_EFER.NXE` is on; while it is off the bit is reserved.
/// [`translate_caching`] also reports the caching bits.
pub fn translate(
    memory: &mut impl PhysicalMemory,
    root: u64,
    address: u64,
) -> Option<(u64, Permissions)> {
    translate_caching(memory, root, address)
        .map(|(physical, permissions, _)| (physical, permissions))
}

/// [`translate`], with what the entry that maps the page says about
/// caching: [`Caching::WriteBack`] if its write-through, cache-disable and
/// PAT bits are all clear, [`Caching::Uncached`] if write-through and
/// cache-disable are set and PAT is clear, and `None` for the other six
/// patterns, which pick PAT entries the library never writes. PAT is bit 7
/// of a 4 KiB page's entry and bit 12 of a 2 MiB or 1 GiB page's (SDM vol.
/// 3A ch. 4, the tables "Format of a Page-Directory Entry that Maps a
/// 2-MByte Page" and "Format of a Page-Directory-Pointer-Table Entry
/// (PDPTE) that Maps a 1-GByte Page"). The caching bits of the entries on
/// the way say how the next table is read, not the page, and are ignored.
pub fn translate_caching(
    memory: &mut impl PhysicalMemory,
    root: u64,
    address: u64,
) -> Option<(u64, Permissions, Option<Caching>)> {
    walk_access(memory, root, address).map(|w| (w.physical, w.permissions, w.caching))
}

/// As [`translate`], with a final boolean giving effective user access.
/// Every entry through the leaf must have U/S set (SDM vol. 3A ch. 4,
/// "Access Rights"). This reports table bits, not processor controls or
/// frame ownership.
pub fn translate_access(
    memory: &mut impl PhysicalMemory,
    root: u64,
    address: u64,
) -> Option<(u64, Permissions, bool)> {
    walk_access(memory, root, address).map(|w| (w.physical, w.permissions, w.user))
}

struct Walk {
    physical: u64,
    permissions: Permissions,
    caching: Option<Caching>,
    user: bool,
}

fn walk_access(memory: &mut impl PhysicalMemory, root: u64, address: u64) -> Option<Walk> {
    half(address)?;
    let mut user = true;
    let mut permissions = Permissions {
        write: true,
        execute: true,
    };
    let mut table = root;
    // Each level's shift, and the bits of the address inside the page an
    // entry at that level maps if it is a leaf: none at the top, 1 GiB,
    // 2 MiB, 4 KiB.
    for (shift, in_page) in [(39, 0), (30, 0x3FFF_FFFF), (21, 0x1F_FFFF), (12, 0xFFF)] {
        let current = *entry(memory.table(table), address, shift);
        if current & PRESENT == 0 {
            return None;
        }
        user &= current & USER != 0;
        permissions.write &= current & WRITABLE != 0;
        permissions.execute &= current & NO_EXECUTE == 0;
        // In a page entry, bit 7 is a caching bit, not the page size.
        if shift == 12 || current & PAGE_SIZE_BIT != 0 {
            if in_page == 0 {
                return None;
            }
            let pat = if shift == 12 { PAT_SMALL } else { PAT_LARGE };
            let caching = match current & (WRITE_THROUGH | CACHE_DISABLE | pat) {
                0 => Some(Caching::WriteBack),
                bits if bits == WRITE_THROUGH | CACHE_DISABLE => Some(Caching::Uncached),
                _ => None,
            };
            return Some(Walk {
                physical: (current & ADDRESS & !in_page) | (address & in_page),
                permissions,
                caching,
                user,
            });
        }
        table = current & ADDRESS;
    }
    None
}

// SDM vol. 3A ch. 4, "4-Level Paging and 5-Level Paging": the entry-format
// tables for PML4, page-directory-pointer, page-directory and page-table
// entries. Upper-level entries here are present and writable with no
// execute-disable bit, so the page entry alone decides what is allowed.
/// Present: the entry is used.
const PRESENT: u64 = 1 << 0;
/// Read/write: writes are allowed (in an upper-level entry, below it).
const WRITABLE: u64 = 1 << 1;
/// User/supervisor: user access requires this bit at every level.
const USER: u64 = 1 << 2;
/// Page-level write-through (PWT): with [`CACHE_DISABLE`] and the PAT bit,
/// picks the page's entry of the page attribute table; in an upper-level
/// entry, how the next table is read.
const WRITE_THROUGH: u64 = 1 << 3;
/// Page-level cache-disable (PCD), the same way.
const CACHE_DISABLE: u64 = 1 << 4;
/// Page size: in a directory-pointer or directory entry, the entry maps a
/// 1 GiB or 2 MiB page instead of pointing to a table.
const PAGE_SIZE_BIT: u64 = 1 << 7;
/// PAT in an entry that maps a 4 KiB page: the same bit as the page size
/// of the levels above.
const PAT_SMALL: u64 = 1 << 7;
/// PAT in an entry that maps a 2 MiB or 1 GiB page.
const PAT_LARGE: u64 = 1 << 12;
/// Execute-disable (AMD: no-execute): instruction fetches are not allowed.
const NO_EXECUTE: u64 = 1 << 63;
/// The physical address of the frame an entry points to: bits 51:12. Bits
/// above the processor's own physical address width are reserved; staying
/// below that width is the caller's job.
const ADDRESS: u64 = 0x000F_FFFF_FFFF_F000;
/// Physical addresses are at most 52 bits wide.
const PHYSICAL_LIMIT: u64 = 1 << 52;

/// Which canonical half `address` is in (`Some(false)` for the low half), or
/// `None` if it is not canonical. With 4-level paging, bits 63:47 of a
/// linear address must all be equal (SDM vol. 3A ch. 4, "4-Level Paging and
/// 5-Level Paging").
fn half(address: u64) -> Option<bool> {
    match address >> 47 {
        0 => Some(false),
        0x1_FFFF => Some(true),
        _ => None,
    }
}

/// The entry for `address` in `table`, whose index is the 9 address bits
/// starting at bit `shift`: 39, 30, 21 and 12 from the top level down.
#[allow(clippy::indexing_slicing)] // A 9-bit index is always below 512.
fn entry(table: &mut [u64; 512], address: u64, shift: u32) -> &mut u64 {
    &mut table[((address >> shift) & 0x1FF) as usize]
}
