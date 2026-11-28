//! Gives the kernel its addresses: builds new address tables that keep
//! everything the firmware mapped and add each copied segment at its kernel
//! address with its own permissions, the kernel's stack below them and the
//! hand-off window below the stack, read-only, switches the processor to
//! them while boot services still run, and proves the kernel is there by
//! walking the tables in use and reading every byte back through the
//! kernel addresses, that the stack is there with its guard page missing,
//! and that the window is there, read-only. The same tables hold the map of
//! all physical memory (`physical`), sized from the memory map before the
//! frames are taken, built from it read again just before the switch, and
//! checked after it, by its own code, and by reading the kernel's pages
//! through it. Safe code over `cpu` and `memory`.

use bismuth_elf::Flags;
use bismuth_elf::place::{
    Fnv1a, HANDOFF_ADDRESS, HANDOFF_PAGES, MAX_SEGMENTS, STACK_BOTTOM, STACK_GUARD, STACK_PAGES,
    TABLE_FRAMES,
};
use bismuth_paging::{self as paging, PAGE_SIZE, Permissions, PhysicalMemory};

use crate::cpu;
use crate::load::Kernel;
use crate::memory::{self, Frames};
use crate::physical::{self, Extent, PhysicalFailure};
use crate::report::{MapFailure, PlaceFailure};
use crate::uefi::BootServices;

/// What the stack's pages allow: reading and writing, never running code.
const STACK: Permissions = Permissions {
    write: true,
    execute: false,
};
// The stack must be writable and must not run code; `check_stack` holds the
// tables to the same rule on its own.
const _: () = assert!(STACK.write && !STACK.execute);

/// What the hand-off window allows the kernel: reading only.
const HANDOFF: Permissions = Permissions {
    write: false,
    execute: false,
};

/// The top-level entry for the top 512 GiB, where the kernel goes.
const KERNEL_ENTRY: usize = 511;

/// Present bit of a table entry (SDM vol. 3A ch. 4, "4-Level Paging and
/// 5-Level Paging", the entry-format tables).
const PRESENT: u64 = 1;

/// What the boot stage found once the kernel was at its addresses.
pub struct Placed {
    /// The sum of every page, read through the kernel addresses.
    pub sum: u64,
    /// The permissions found for each segment, in file order.
    permissions: [Permissions; MAX_SEGMENTS],
    /// How many segments there are.
    count: usize,
    /// Whether `CR0.WP` is set, so ring 0 cannot write read-only pages.
    pub write_protect: bool,
    /// The physical address of the stack's first page.
    pub stack: u64,
    /// The physical address of the block of table frames.
    pub tables: u64,
    /// How many frames the block has: `TABLE_FRAMES` for the kernel's
    /// addresses and those the map of physical memory takes.
    pub table_frames: u64,
    /// The hand-off structure's pages, cleared, at their physical address
    /// (the firmware's mappings keep that), which the tables also map
    /// read-only at `HANDOFF_ADDRESS`.
    pub handoff: &'static mut [u8],
    /// What the map of physical memory holds, as checked.
    pub physical: Physical,
}

/// The map of physical memory, as the check found it.
#[derive(Debug, Clone, Copy, Default)]
pub struct Physical {
    /// Where physical address 0 appears.
    pub base: u64,
    /// How many bytes of physical addresses it covers, from 0.
    pub reach: u64,
    /// How many 2 MiB blocks are mapped.
    pub blocks: u64,
    /// How many tables it took.
    pub tables: u64,
    /// The kernel's copied pages, read through it.
    pub sum: u64,
}

impl Placed {
    /// The permissions found for each segment, in file order.
    pub fn permissions(&self) -> impl ExactSizeIterator<Item = Permissions> {
        self.permissions.into_iter().take(self.count)
    }
}

/// Builds the tables for `kernel` and its stack, switches to them and
/// checks the result.
pub fn place(boot_services: &BootServices, kernel: &Kernel) -> Result<Placed, MapFailure> {
    if cpu::cr4() & cpu::CR4_LA57 != 0 {
        return Err(MapFailure::FiveLevel);
    }
    if !cpu::has_no_execute() {
        return Err(MapFailure::NoExecuteUnsupported);
    }
    // The map of physical memory needs one directory per gigabyte that
    // holds memory and one directory-pointer table, taken in the same
    // block as the kernel's tables. Reading the map allocates its buffer,
    // and taking the block changes the map again, so it is read once more
    // below, after the last allocation here.
    let (memory_map, stride) = boot_services
        .memory_map_now()
        .map_err(|status| MapFailure::Physical(PhysicalFailure::NoMap { status }))?;
    let sized = physical::extent(memory_map, stride).map_err(MapFailure::Physical)?;
    let mut frames = Frames::new(boot_services, TABLE_FRAMES + sized.tables)?;
    let status = |failure| match failure {
        PlaceFailure::Firmware { status, .. } => Some(status),
        _ => None,
    };
    // Loader data, like the segments' pages, cleared and never freed.
    let (stack, _) = boot_services
        .allocate_pages(STACK_PAGES, 0)
        .map_err(|failure| MapFailure::NoStack {
            status: status(failure),
        })?;
    // The same, for the hand-off structure, which is written only after
    // boot services end: allocating then would be too late.
    let (handoff_physical, handoff) =
        boot_services
            .allocate_pages(HANDOFF_PAGES, 0)
            .map_err(|failure| MapFailure::NoHandoffPages {
                status: status(failure),
            })?;
    let root = frames.root();
    let firmware = cpu::cr3();
    // SAFETY: `firmware` was just read from CR3, and boot services run.
    let entries = unsafe { memory::firmware_root(firmware & cpu::CR3_ADDRESS) };
    if entries
        .get(KERNEL_ENTRY)
        .is_some_and(|entry| entry & PRESENT != 0)
    {
        return Err(MapFailure::TopEntryUsed);
    }
    physical::entry_free(&entries).map_err(MapFailure::Physical)?;
    *frames.table(root) = entries;

    let efer = cpu::efer();
    if efer & cpu::EFER_NXE == 0 {
        // SAFETY: only `EFER_NXE` is turned on, while it is off, and the
        // processor has no-execute pages (checked above).
        unsafe { cpu::set_efer(efer | cpu::EFER_NXE) }
        if cpu::efer() & cpu::EFER_NXE == 0 {
            return Err(MapFailure::NoExecuteNotOn);
        }
    }
    for (segment, loaded) in kernel.segments().enumerate() {
        // At most `PAGE_LIMIT` pages, so this cannot overflow.
        let length = loaded.pages * PAGE_SIZE;
        let permissions = permissions(loaded.flags);
        paging::map(
            &mut frames,
            root,
            loaded.address,
            loaded.physical,
            length,
            permissions,
        )
        .map_err(|error| MapFailure::Map {
            segment,
            address: loaded.address,
            error,
        })?;
    }
    // At most 16 pages, below every segment; the guard page is left out.
    paging::map(
        &mut frames,
        root,
        STACK_BOTTOM,
        stack,
        STACK_PAGES * PAGE_SIZE,
        STACK,
    )
    .map_err(|error| MapFailure::StackMap { error })?;
    // Eight pages below the stack's guard page, in the stack's 2 MiB.
    paging::map(
        &mut frames,
        root,
        HANDOFF_ADDRESS,
        handoff_physical,
        HANDOFF_PAGES * PAGE_SIZE,
        HANDOFF,
    )
    .map_err(|error| MapFailure::HandoffMap { error })?;
    // The memory map as it is after every allocation above; nothing
    // allocates between here and the check.
    let (memory_map, stride) = boot_services
        .memory_map_now()
        .map_err(|status| MapFailure::Physical(PhysicalFailure::NoMap { status }))?;
    let extent = physical::extent(memory_map, stride).map_err(MapFailure::Physical)?;
    if extent.tables > sized.tables {
        return Err(MapFailure::Physical(PhysicalFailure::Grew {
            taken: sized.tables,
            needed: extent.tables,
        }));
    }
    let before = frames.used();
    physical::build(&mut frames, root, memory_map, stride, extent.reach)
        .map_err(MapFailure::Physical)?;
    let taken = frames.used() - before;
    // SAFETY: `root` is a 4 KiB-aligned frame below 2^52 (`Frames::new`).
    // It holds the firmware's 512 top-level entries, so everything mapped
    // before, this program and the firmware among it, translates as
    // before. Entries 511 and 256 were empty and now lead only to new
    // tables, in frames of their own: 511 maps the kernel's pages, which
    // nothing runs from, and 256 maps physical memory again, at other
    // addresses, not executable, which nothing uses before the check
    // below. The frames are loader data, never freed. From here on the
    // boot stage does not write them; the processor sets accessed and dirty
    // bits, and a firmware service may edit tables it finds through CR3:
    // the lower tables it shares with the firmware's own, and the new
    // top-level table. Relied on: such edits keep the firmware's own
    // mappings valid, as they must for the firmware's tables, and leave
    // entries 511 and 256, which the firmware did not use, alone. The walks
    // below check the kernel's, the stack's and the map's mappings after
    // any such edits. The stack's pages and the hand-off pages are like the
    // segments': loader data, never freed, mapped under entry 511 and in
    // the map (besides the firmware's own mapping of all memory), and not
    // used by anything yet.
    unsafe { cpu::set_cr3(firmware & !cpu::CR3_ADDRESS | root) }
    let mut placed = check(&mut frames, kernel, handoff)?;
    check_stack(&mut frames, stack)?;
    check_handoff(&mut frames, handoff_physical)?;
    placed.physical = check_physical(&mut frames, kernel, memory_map, stride, extent, taken)?;
    placed.stack = stack;
    placed.tables = frames.root();
    placed.table_frames = frames.count();
    Ok(placed)
}

/// Checks the map of physical memory in the tables in use against the
/// memory map it was built from (`physical::check`, written apart from the
/// code that built it), then reads every page of the kernel's copy through
/// the map: their sum must be the copy's.
fn check_physical(
    frames: &mut Frames,
    kernel: &Kernel,
    memory_map: &[u8],
    stride: usize,
    extent: Extent,
    taken: u64,
) -> Result<Physical, MapFailure> {
    let live = cpu::cr3() & cpu::CR3_ADDRESS;
    let blocks = physical::check(memory_map, stride, extent, taken, |address| {
        paging::translate(frames, live, address)
    })
    .map_err(MapFailure::Physical)?;
    let mut sum = Fnv1a::new();
    for (segment, loaded) in kernel.segments().enumerate() {
        // SAFETY: the segment's pages were allocated before the memory map
        // was read the second time, so they lie in a descriptor it lists,
        // and the check just found the first and last byte of every 2 MiB
        // of every such descriptor mapped through the map to itself,
        // readable, under the tables in CR3, which the boot stage does not
        // change before it stops; and it found no frame taken for a
        // last-level table, so each of those 2 MiB is one 2 MiB page, and
        // every byte between those two reaches itself too. The pages were
        // copied and read back already, and nothing writes them.
        let bytes = unsafe { memory::through_map(loaded.physical, loaded.pages) }
            .ok_or(MapFailure::Physical(PhysicalFailure::ReadBack { segment }))?;
        sum.add(bytes);
    }
    let (copied, read) = (kernel.sum(), sum.value());
    if read != copied {
        return Err(MapFailure::Physical(PhysicalFailure::Sum { copied, read }));
    }
    Ok(Physical {
        base: physical::BASE,
        reach: extent.reach,
        blocks,
        tables: taken,
        sum: read,
    })
}

/// Walks the tables in use for every page of the hand-off window, whose
/// first page is at physical address `handoff`: each must lead to its own
/// frame, read-only and not executable, the rule stated here as for the
/// stack.
fn check_handoff(frames: &mut Frames, handoff: u64) -> Result<(), MapFailure> {
    let live = cpu::cr3() & cpu::CR3_ADDRESS;
    for page in 0..HANDOFF_PAGES {
        let address = HANDOFF_ADDRESS + page * PAGE_SIZE;
        let expected = handoff + page * PAGE_SIZE;
        let found = paging::translate(frames, live, address);
        let good = matches!(found, Some((frame, Permissions { write: false, execute: false }))
            if frame == expected);
        if !good {
            return Err(MapFailure::HandoffWalk {
                address,
                found,
                expected,
            });
        }
    }
    Ok(())
}

/// Walks the tables in use for every page of the stack, whose first page
/// is at physical address `stack`: each must lead to its own frame, read
/// and write, not executable. The guard page below it must not be mapped.
fn check_stack(frames: &mut Frames, stack: u64) -> Result<(), MapFailure> {
    let live = cpu::cr3() & cpu::CR3_ADDRESS;
    for page in 0..STACK_PAGES {
        let address = STACK_BOTTOM + page * PAGE_SIZE;
        let expected = stack + page * PAGE_SIZE;
        let found = paging::translate(frames, live, address);
        // The rule, stated here rather than taken from `STACK`, so that a
        // mistake in the mapping cannot also change what is expected: the
        // page's own frame, writable, and not executable.
        let good = matches!(found, Some((frame, Permissions { write: true, execute: false }))
            if frame == expected);
        if !good {
            return Err(MapFailure::StackWalk {
                address,
                found,
                expected,
            });
        }
    }
    match paging::translate(frames, live, STACK_GUARD) {
        None => Ok(()),
        Some(_) => Err(MapFailure::GuardMapped {
            address: STACK_GUARD,
        }),
    }
}

/// Walks the tables in use for every page of every segment, then reads the
/// segments back through their kernel addresses.
fn check(
    frames: &mut Frames,
    kernel: &Kernel,
    handoff: &'static mut [u8],
) -> Result<Placed, MapFailure> {
    let live = cpu::cr3() & cpu::CR3_ADDRESS;
    let mut placed = Placed {
        sum: 0,
        permissions: [Permissions {
            write: false,
            execute: false,
        }; MAX_SEGMENTS],
        count: 0,
        write_protect: cpu::cr0() & cpu::CR0_WP != 0,
        stack: 0,
        tables: 0,
        table_frames: 0,
        handoff,
        physical: Physical::default(),
    };
    let mut sum = Fnv1a::new();
    for ((segment, loaded), slot) in kernel.segments().enumerate().zip(&mut placed.permissions) {
        let expected = permissions(loaded.flags);
        for page in 0..loaded.pages {
            let offset = page * PAGE_SIZE;
            let address = loaded.address.wrapping_add(offset);
            let frame = loaded.physical + offset;
            let found = paging::translate(frames, live, address);
            if found != Some((frame, expected)) {
                return Err(MapFailure::Walk {
                    segment,
                    address,
                    found,
                    expected: (frame, expected),
                });
            }
        }
        *slot = expected;
        placed.count += 1;
        // SAFETY: the walk just found every page of the segment mapped,
        // readable, to its copied pages under the tables in CR3, and the
        // boot stage changes neither before it stops.
        let bytes = unsafe { memory::kernel_pages(loaded.address, loaded.pages) }
            .ok_or(MapFailure::ReadBack { segment })?;
        sum.add(bytes);
    }
    placed.sum = sum.value();
    let copied = kernel.sum();
    if placed.sum != copied {
        return Err(MapFailure::Sum {
            copied,
            read: placed.sum,
        });
    }
    Ok(placed)
}

/// What a segment's pages allow besides reading.
fn permissions(flags: Flags) -> Permissions {
    Permissions {
        write: flags.write,
        execute: flags.execute,
    }
}
