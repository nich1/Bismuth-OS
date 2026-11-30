//! Bismuth's kernel.
//!
//! The boot stage maps this ELF file at its addresses, gives it a stack and
//! jumps to its entry point, the stub `cpu::_start`; the state it is entered
//! in is written down in `docs/boot.md`, "How the kernel is entered". The
//! kernel checks what of that state it can, loads its own descriptor tables
//! in place of the firmware's, reads the hand-off structure the boot stage
//! left it, prints what it was told, proves the map of physical memory from
//! its own side and prints what it found, reads the ACPI tables through the
//! map and prints what interrupt hardware they describe, sets up its free
//! memory, switches to an address table of its own and maps the local
//! interrupt controller into its device area, runs its leak test, sets up
//! the interrupt controllers, calibrates its timer and takes ten timer
//! interrupts, finds the MCFG among the ACPI tables and walks the PCI
//! buses it describes, printing a line for each function found, reaches
//! the first NVMe controller found and prints what its registers say,
//! resets it and turns its bus mastering off and prints that, then, if
//! the boot stage found a screen, maps its frame buffer, replays the lines
//! printed so far onto it and draws every later line there as well as on
//! the serial port, then prints one more line, and stops.

#![no_std]
#![no_main]

mod acpi;
mod controllers;
mod cpu;
mod deliberate;
mod device;
mod disk;
mod dma;
mod ecam;
mod entry;
mod fault;
mod found;
mod frames;
mod handoff;
mod lend;
mod load;
mod mirror;
mod nvme;
mod pci;
mod physical;
mod port;
mod proof;
mod screen;
mod serial;
mod space;
mod storage;
mod takeover;
mod timing;
mod vectors;

use core::panic::PanicInfo;

use bismuth_paging::PhysicalMemory;

/// The line the boot test looks for once the kernel runs.
const KERNEL_MESSAGE: &str = "BISMUTH KERNEL OK\n";
/// The line the panic handler prints.
const PANIC_MESSAGE: &str = "BISMUTH KERNEL PANIC\n";
/// The start of the line printed when the entry state breaks the contract.
const ENTRY_ERROR: &str = "BISMUTH KERNEL ENTRY ERROR: ";
/// The start of the line printed when the hand-off structure is unusable.
const HANDOFF_ERROR: &str = "BISMUTH KERNEL HANDOFF ERROR: ";
/// The start of the line printed when the map of physical memory is not
/// what the hand-off says.
const PHYSICAL_ERROR: &str = "BISMUTH KERNEL PHYSICAL MAP ERROR: ";

/// The kernel proper, called by the entry stub with the hand-off
/// structure's address, and the stack pointer and `RFLAGS` as they were at
/// the entry point.
extern "sysv64" fn kernel_main(handoff: u64, stack_pointer: u64, flags: u64) -> ! {
    if let Err(error) = entry::check(stack_pointer, flags) {
        let serial = serial::Com1::init();
        let (text, value) = entry::reason(error);
        serial.write_str(ENTRY_ERROR);
        serial.write_str(text);
        if let Some(value) = value {
            serial.write_str(" ");
            serial.write_hex(value);
        }
        serial.write_str("\n");
        stop_failed();
    }
    // The kernel's own tables first, so that a fault from here on, while
    // reading the hand-off among the rest, is reported by its own handlers.
    takeover::run();
    let serial = serial::Com1::init();
    // The records kept for as long as the kernel runs, each lent once from
    // its static (`docs/kernel.md`, "Records that live for the whole run"),
    // so that this frame holds only references to them.
    let table_frames = first_loan(
        frames::table_frames(),
        "the record of table frames",
        &serial,
    );
    let devices = first_loan(space::device_area(), "the device area", &serial);
    let kept = first_loan(ecam::kept(), "the record of what the walk keeps", &serial);
    let driver = first_loan(storage::driver(), "the NVMe driver's record", &serial);
    let read = entry::check_handoff(handoff).and_then(|()| {
        // SAFETY: the entry checks passed and the address is the window
        // the entry contract names, which the boot stage mapped and wrote.
        let bytes = unsafe { handoff::window() };
        let read = bismuth_handoff::Handoff::read(bytes).map_err(entry::HandoffError::Read)?;
        let map = read
            .physical_map()
            .ok_or(entry::HandoffError::NoPhysicalMap)?;
        // The reader has held the fields to the rules `Physical::new`
        // checks again, so this refusal is not expected.
        let physical = physical::Physical::new(map).ok_or(entry::HandoffError::Read(
            bismuth_handoff::ReadError::BadPhysicalMap,
        ))?;
        Ok((read, physical))
    });
    let (read, physical) = match read {
        Ok((read, physical)) => {
            let memory = entry::memory(&read);
            let mut digits = [0; 20];
            serial.write_str("BISMUTH KERNEL MEMORY regions=");
            serial.write_str(entry::decimal(memory.regions, &mut digits));
            serial.write_str(" usable=");
            serial.write_str(entry::decimal(memory.usable, &mut digits));
            serial.write_str(" kernel=");
            serial.write_str(entry::decimal(memory.kernel, &mut digits));
            serial.write_str("\n");
            (read, physical)
        }
        Err(error) => {
            let (text, value) = entry::handoff_reason(error);
            serial.write_str(HANDOFF_ERROR);
            serial.write_str(text);
            if let Some(value) = value {
                serial.write_str(" ");
                serial.write_hex(value);
            }
            serial.write_str("\n");
            stop_failed();
        }
    };
    if cfg!(feature = "panic-at-entry") {
        panic!("the panic-at-entry test feature is on");
    }
    // Before the first read through the map: if the map is not at the
    // stated base, that read faults, and this line says which step did.
    serial.write_str("BISMUTH KERNEL CHECKING PHYSICAL MAP base=");
    serial.write_hex(physical.base());
    serial.write_str("\n");
    // How deep the proof takes the stack, so that a change that makes it
    // much deeper shows in the boot test before it overflows.
    cpu::mark_stack();
    let proved = prove_map(&read, &physical);
    let stack = cpu::stack_used();
    let frame = match proved {
        Ok(proved) => {
            let mut digits = [0; 20];
            serial.write_str("BISMUTH KERNEL PHYSICAL MAP blocks=");
            serial.write_str(entry::decimal(proved.blocks, &mut digits));
            serial.write_str(" tables=");
            serial.write_str(entry::decimal(proved.tables, &mut digits));
            serial.write_str(" reach=");
            serial.write_str(entry::decimal(physical.reach() >> 20, &mut digits));
            serial.write_str("MiB frame=");
            serial.write_str(entry::decimal(proved.frame / 4096, &mut digits));
            serial.write_str(" stack=");
            serial.write_str(entry::decimal(stack, &mut digits));
            serial.write_str("\n");
            proved.frame
        }
        Err(error) => {
            let (text, value) = proof::reason(error);
            serial.write_str(PHYSICAL_ERROR);
            serial.write_str(text);
            if let Some(value) = value {
                serial.write_str(" ");
                serial.write_hex(value);
            }
            serial.write_str("\n");
            stop_failed();
        }
    };
    // The ACPI tables, through the map. Without them the next steps (the
    // interrupt controllers) cannot be taken, so an error stops the kernel
    // like the others. A listed table it does without that cannot be read
    // is a line of its own, for the first few, and the reading goes on.
    let memory = AcpiMemory {
        read: &read,
        physical: &physical,
    };
    let mut skips = acpi::SkipLines::new();
    // How deep the reading takes the stack, for the line.
    cpu::mark_stack();
    let result = acpi::read_tables(&read, &memory, &mut |skip| {
        if let Some(line) = skips.line(&skip) {
            print_line(&serial, &line);
        }
    });
    let stack = cpu::stack_used();
    if let Some(line) = skips.more() {
        print_line(&serial, &line);
    }
    let tables = match result {
        Ok(tables) => {
            serial.write_str(acpi::summary_line(&tables.summary, stack).as_str());
            tables
        }
        Err(error) => {
            serial.write_str(acpi::error_line(&error).as_str());
            serial.write_str("\n");
            stop_failed();
        }
    };
    serial.write_str("\n");
    // The free memory, kept here for as long as the kernel runs: this
    // function never returns. Later steps borrow it to allocate.
    let mut memory = free_memory(&read, &physical, table_frames, &serial);
    // The kernel's own top-level table, from the tracker, and the switch
    // to it: from here on nothing of the firmware's is mapped. It needs the
    // tracker, so it comes after it; the deliberate faults come after it,
    // so they show the fault path works on the kernel's own table.
    let root = own_tables(&mut memory, &physical, &serial);
    // The first device mapping, under the kernel's own table.
    let lapic = map_lapic(
        &mut memory,
        root,
        devices,
        &physical,
        tables.summary.local,
        &serial,
    );
    // The leak test, once the tables have taken their frames, so its
    // counts include them.
    leak_test(&mut memory, &physical, &serial);
    // The interrupt controllers, the reference clock and the timer, after
    // the leak test, so its line keeps its counts, and before the
    // deliberate faults, so every fault is taken with the controllers set
    // up (`docs/kernel.md`, "The interrupt controllers"). The reference
    // clock is kept for the later waits that need time.
    let clock = start_timer(
        &mut memory,
        root,
        devices,
        &physical,
        &lapic,
        &tables,
        &serial,
    );
    // The PCI buses, once the leak test has its counts and the timer has
    // ticked: the buses walked are mapped into the device area after the
    // interrupt controllers' and the HPET's pages, and their table frames
    // counted.
    // What the walk found and the buses' mappings go into `kept`, for the
    // drivers, for as long as the kernel runs.
    ecam::walk_buses(
        &mut memory,
        root,
        devices,
        &tables.mcfg,
        &physical,
        kept,
        &serial,
    );
    // The first NVMe controller the walk kept: its register block sized,
    // mapped after the buses' pages, decoding on, its registers read, then
    // reset, timed by the clock, and its bus mastering turned off; then
    // brought up with admin queues of the kernel's own and asked who it
    // is, what it was given kept in `driver` for good. Any failure is a
    // line and the kernel goes on.
    storage::read_controller(
        &mut memory,
        root,
        devices,
        &physical,
        kept,
        &clock,
        driver,
        &serial,
    );
    // The screen, if the boot stage found one, last before the deliberate
    // faults: the lines printed so far are replayed onto it from the early
    // text, and from here every line is drawn there too, the fault reports
    // among them. Its frame buffer is mapped into the device area after
    // the controllers', the HPET's and the PCI buses' pages. Any refusal is
    // a line and the kernel goes on with the serial port only.
    mirror::start(&mut memory, root, devices, &physical, &read, &serial);
    deliberate::make_if_asked(&deliberate::Targets {
        physical: &physical,
        frame,
        // A loop of blocks times regions, so only in the kernel that uses
        // it.
        hole: if cfg!(feature = "fault-read-hole") {
            proof::hole(&read, physical.reach())
        } else {
            None
        },
        device: lapic.address(),
    });
    // Lines enough to scroll the screen, for the boot test's capture.
    if cfg!(feature = "screen-scroll") {
        for number in 1..=screen::SCROLL_LINES {
            screen::scroll_line(number, &mut |text| serial.write_str(text));
        }
    }
    serial.write_str(KERNEL_MESSAGE);
    #[cfg(feature = "qemu-exit")]
    port::qemu_exit(port::KERNEL_SUCCESS);
    cpu::halt_forever()
}

/// What the kernel found when it checked the map of physical memory.
struct Proved {
    /// The 2 MiB pages under the map's top-level entry.
    blocks: u64,
    /// The tables under it.
    tables: u64,
    /// The free page it wrote to and restored.
    frame: u64,
}

/// The kernel's own proof of the map of physical memory: from the
/// top-level table in CR3, read through the map, the map's address of that
/// table must lead back to it, so the table read is the processor's; every
/// entry under the map's top-level entry must be what the hand-off's
/// regions and the map's base and reach call for (`proof::check_map`); its
/// own code must lead to memory the hand-off lists as the kernel's, run but
/// not written; and a pattern written to a free page through the map must
/// read back, then what was there is put back.
fn prove_map(
    read: &bismuth_handoff::Handoff,
    physical: &physical::Physical,
) -> Result<Proved, proof::ProofError> {
    use proof::ProofError;
    let root = cpu::cr3() & cpu::CR3_ADDRESS;
    let outside = |outside: physical::Outside| ProofError::OutsideMap(outside.physical);
    // SAFETY: the tables are only given to `translate` from the top-level
    // table in CR3, which asks for that table and the ones its entries lead
    // to, all tables the processor uses: the boot stage's own and the
    // firmware's lower ones, in loader and boot-services memory, which the
    // map covers. That holds if the hand-off's base is where the map is,
    // which the first lookup checks: with another base the reads land
    // elsewhere in the kernel's half, where the boot stage's tables hold
    // only memory (the map, the kernel's own pages) and what the
    // firmware's top-level table had there (none under 257 in QEMU), and an
    // address with nothing mapped faults into the kernel's own report.
    let mut tables = unsafe { physical::Tables::new(physical) };
    let own = physical.address(root, 4096).map_err(outside)?;
    let found = bismuth_paging::translate(&mut tables, root, own);
    if let Some(outside) = tables.outside {
        return Err(ProofError::OutsideMap(outside.physical));
    }
    proof::check_root(root, found)?;
    let (tables_found, blocks) = proof::check_map(
        read,
        physical.base(),
        physical.reach(),
        root,
        |table, index| {
            // SAFETY: the walk reads `root`, the top-level table in CR3,
            // just shown to be the one read through the map, and the tables
            // its map entry leads to: the boot stage's, which the
            // processor uses, in loader memory the map covers.
            unsafe { physical.read_entry(table, index) }.ok()
        },
    )?;
    let code = kernel_main as extern "sysv64" fn(u64, u64, u64) -> ! as usize as u64;
    let found = bismuth_paging::translate(&mut tables, root, code);
    if let Some(outside) = tables.outside {
        return Err(ProofError::OutsideMap(outside.physical));
    }
    proof::check_code(read, code, found)?;
    let frame = proof::free_frame(read).ok_or(ProofError::NoFreeFrame)?;
    proof::write_test(
        frame,
        // SAFETY: `frame` is the last page of a usable region: free memory
        // the firmware gave up, which nothing else uses, inside the reach
        // (the reader holds usable regions to it), mapped writable through
        // the map at its own address as `check_map` just found for every
        // covered block. Every access is aligned and inside its 4 KiB, and
        // the test puts back what was there.
        |at| unsafe { physical.read_u64(at) }.unwrap_or(0),
        |at, value| {
            // SAFETY: as for the read just above.
            let _ = unsafe { physical.write_u64(at, value) };
        },
    )?;
    Ok(Proved {
        blocks,
        tables: tables_found,
        frame,
    })
}

/// The ACPI tables' bytes, read in place through the map of physical
/// memory, and only where the hand-off's regions allow.
struct AcpiMemory<'a> {
    read: &'a bismuth_handoff::Handoff<'a>,
    physical: &'a physical::Physical,
}

impl acpi::Memory for AcpiMemory<'_> {
    fn bytes(&self, at: u64, length: u64) -> Result<&[u8], acpi::Refusal> {
        acpi::allowed(self.read, self.physical.reach(), at, length)?;
        // SAFETY: `allowed` has just found every byte in regions the
        // hand-off lists as ACPI reclaimable or ACPI preserved, inside the
        // reach. Those kinds are covered by the map, and the kernel's proof
        // found every block that holds covered memory mapped, so every byte
        // is mapped and readable. Nothing in the kernel writes those kinds.
        // The firmware does write some ACPI preserved memory while the
        // system runs, but not the tables read here: of the tables only
        // the FACS is rewritten, and it is never asked for. So the slice
        // stays as it is while it lives.
        unsafe { self.physical.bytes(at, length) }.map_err(|_| acpi::Refusal::OutsideReach)
    }
}

/// The kernel's free memory: the frame tracker, whose bitmap and the copy
/// of the hand-off's regions lie in one block of usable memory reached
/// through the map (`frames::plan` says where), marked in use for good;
/// and the record of the frames the kernel's own address tables took,
/// whose tokens it keeps for good, lent from its static.
struct Memory {
    tracker: frames::Frames<'static>,
    tables: TablesLoan,
    regions: frames::Copied<'static>,
    plan: frames::Plan,
}

/// The record of table frames as [`Memory`] holds it: the loan from its
/// static, in a field that is not itself a reference, so that the steps
/// that lend tables borrow it (`&mut memory.tables`) as they did when the
/// record was a value inside `Memory`. The screen's step
/// (`mirror::map`) borrows it so too, and was left as it is while another
/// change rewrote that file; that change is in, so the field can now be
/// the plain reference and those borrows `memory.tables`, a later change.
struct TablesLoan(&'static mut frames::TableFrames);

impl core::ops::Deref for TablesLoan {
    type Target = frames::TableFrames;

    fn deref(&self) -> &frames::TableFrames {
        self.0
    }
}

impl core::ops::DerefMut for TablesLoan {
    fn deref_mut(&mut self) -> &mut frames::TableFrames {
        self.0
    }
}

/// The start of the line printed when the kernel cannot track its memory.
const FRAMES_ERROR: &str = "BISMUTH KERNEL FRAMES ERROR: ";
/// The start of the line printed when the leak test fails.
const LEAK_ERROR: &str = "BISMUTH KERNEL LEAK TEST ERROR: ";

/// The start of the line printed when a record the kernel keeps for good
/// is asked for a second time.
const RECORD_ERROR: &str = "BISMUTH KERNEL RECORD ERROR: ";

/// `record`, the first loan of a record kept for as long as the kernel
/// runs; if it is `None`, the record was lent before, which the kernel never
/// does: prints `BISMUTH KERNEL RECORD ERROR: <name> was lent before` and
/// stops.
fn first_loan<T>(
    record: Option<&'static mut T>,
    name: &str,
    serial: &serial::Com1,
) -> &'static mut T {
    match record {
        Some(record) => record,
        None => {
            serial.write_str(RECORD_ERROR);
            serial.write_str(name);
            serial.write_str(" was lent before\n");
            stop_failed()
        }
    }
}

/// Prints `start`, the reason and its number, and stops.
fn fail(serial: &serial::Com1, start: &str, (text, value): (&str, Option<frames::Value>)) -> ! {
    serial.write_str(start);
    serial.write_str(text);
    match value {
        Some(frames::Value::Count(count)) => {
            serial.write_str(" ");
            serial.write_str(entry::decimal(count, &mut [0; 20]));
        }
        Some(frames::Value::Address(at)) => {
            serial.write_str(" ");
            serial.write_hex(at);
        }
        None => {}
    }
    serial.write_str("\n");
    stop_failed()
}

/// Sets up the frame tracker, with `tables` its record of table frames, and
/// prints `BISMUTH KERNEL FRAMES ...`; on a failure prints its error line
/// and stops.
fn free_memory(
    read: &bismuth_handoff::Handoff,
    physical: &physical::Physical,
    tables: &'static mut frames::TableFrames,
    serial: &serial::Com1,
) -> Memory {
    let memory = match track_frames(read, physical, tables) {
        Ok(memory) => memory,
        Err(error) => fail(serial, FRAMES_ERROR, frames::reason(error)),
    };
    let counts = memory.tracker.counts();
    let mut digits = [0; 20];
    serial.write_str("BISMUTH KERNEL FRAMES covered=");
    serial.write_str(entry::decimal(counts.covered, &mut digits));
    serial.write_str(" held=");
    serial.write_str(entry::decimal(memory.plan.held, &mut digits));
    serial.write_str(" usable=");
    serial.write_str(entry::decimal(counts.usable, &mut digits));
    serial.write_str(" free=");
    serial.write_str(entry::decimal(counts.free, &mut digits));
    serial.write_str(" in-use=");
    serial.write_str(entry::decimal(counts.in_use, &mut digits));
    serial.write_str(" bitmap=");
    serial.write_hex(memory.plan.block);
    serial.write_str("\n");
    memory
}

/// Runs the leak test and prints `BISMUTH KERNEL LEAK TEST ...`; on a
/// failure prints its error line and stops.
fn leak_test(memory: &mut Memory, physical: &physical::Physical, serial: &serial::Com1) {
    let mut digits = [0; 20];
    let mut lent = LeakMemory {
        physical,
        regions: memory.regions,
        plan: memory.plan,
    };
    match frames::leak_test(&mut memory.tracker, &mut lent, frames::LEAK_FRAMES) {
        Ok(leak) => {
            serial.write_str("BISMUTH KERNEL LEAK TEST frames=");
            serial.write_str(entry::decimal(leak.frames, &mut digits));
            serial.write_str(" before=");
            serial.write_str(entry::decimal(leak.before.free, &mut digits));
            serial.write_str(" during=");
            serial.write_str(entry::decimal(leak.during.free, &mut digits));
            serial.write_str(" after=");
            serial.write_str(entry::decimal(leak.after.free, &mut digits));
            serial.write_str(" in-use=");
            serial.write_str(entry::decimal(leak.after.in_use, &mut digits));
            serial.write_str(" recount=");
            serial.write_str(entry::decimal(leak.recount.free, &mut digits));
            serial.write_str("\n");
        }
        Err(error) => fail(serial, LEAK_ERROR, frames::leak_reason(error)),
    }
}

/// Prints a line `space` built and a newline.
fn print_line(serial: &serial::Com1, line: &acpi::Line) {
    serial.write_str(line.as_str());
    serial.write_str("\n");
}

/// Prints the clock's fallback line if HPET tables were listed and the
/// reading refused every one, with the last one's reason. A function of its
/// own, never inlined, so that its line is not in `start_timer`'s frame,
/// which the `TIMER` line's stack figure counts.
#[inline(never)]
fn refused_hpet(serial: &serial::Com1, hpet: &acpi::Optional<bismuth_timers::hpet::Description>) {
    if let acpi::Optional::Refused(error) = hpet {
        print_line(serial, &timing::refused_hpet_line(error));
    }
}

/// Builds the kernel's own top-level table, switches to it and checks it,
/// and prints `BISMUTH KERNEL ADDRESS SPACE ...`; returns the table's
/// physical address. On a failure prints its error line and stops.
fn own_tables(memory: &mut Memory, physical: &physical::Physical, serial: &serial::Com1) -> u64 {
    match switch(memory, physical) {
        Ok(switched) => {
            print_line(serial, &space::switch_line(&switched));
            switched.root
        }
        Err(error) => {
            print_line(serial, &space::switch_error_line(error));
            stop_failed()
        }
    }
}

/// The switch itself (`docs/kernel.md`, "The kernel's own address
/// tables"): what to keep of the boot stage's top-level table, the points
/// to look up and that each needed one lies under a kept entry, the
/// lookups before, the new table in a frame from the tracker, the switch,
/// then CR3, the lookups again, and the new table's entries.
fn switch(
    memory: &mut Memory,
    physical: &physical::Physical,
) -> Result<space::Switched, space::SpaceError> {
    use space::SpaceError;
    let old = cpu::cr3() & cpu::CR3_ADDRESS;
    let kept = space::kept(physical.base(), old, |index| {
        // SAFETY: `old` is the top-level table in CR3, which the proof of
        // the map showed is read through the map.
        unsafe { physical.read_entry(old, index) }.ok()
    })?;
    let (gdt, idt) = cpu::descriptor_bases();
    let (tss, interrupt_stacks) = takeover::fault_path();
    let points = space::points(&space::Needed {
        code: kernel_main as extern "sysv64" fn(u64, u64, u64) -> ! as usize as u64,
        gdt,
        idt,
        tss,
        interrupt_stacks,
        map_base: physical.base(),
        reach: physical.reach(),
        block: memory.plan.block,
    });
    space::check_needed(&points)?;
    let before = lookups(physical, old, &points)?;
    space::check_before(&points, &before)?;
    // SAFETY: the regions are the kernel's copy and the map was proved.
    // Used to take the kernel's top-level table, whose token the record of
    // table frames keeps, and write it before it is in use.
    let mut tables = unsafe {
        physical::OwnTables::new(
            physical,
            &mut memory.tracker,
            &mut memory.tables,
            memory.regions.regions(),
        )
    };
    let root = match tables.allocate_frame() {
        Some(root) => root,
        None if tables.full => return Err(SpaceError::TablesFull(frames::TABLE_RUNS as u64)),
        None => return Err(SpaceError::NoFrame),
    };
    // Frames come out of the tracker as the last user left them: the
    // whole table is written, the two kept entries and zeros.
    for (index, entry) in (0u64..).zip(tables.table(root).iter_mut()) {
        *entry = space::root_entry(&kept, index);
    }
    if let Some(at) = tables.refused {
        return Err(SpaceError::NotLent(at));
    }
    let frames = tables.taken;
    // SAFETY: `root` is a frame of the kernel's, 4 KiB-aligned, holding the
    // boot stage's own entries 256 and 511 and nothing else, so every
    // address under them leads where it did: the code running, the stack,
    // the hand-off window and the map. `check_needed` found the descriptor
    // tables, the task state segment and the emergency stacks under them;
    // the serial port is reached through I/O ports, not memory.
    unsafe { cpu::switch_tables(root) };
    let cr3 = cpu::cr3() & cpu::CR3_ADDRESS;
    if cr3 != root {
        return Err(SpaceError::NotInCr3(cr3));
    }
    let after = lookups(physical, root, &points)?;
    space::check_after(&points, &before, &after)?;
    space::check_root(&kept, root, |index| {
        // SAFETY: `root` is the top-level table in CR3 now, in usable
        // memory the map covers.
        unsafe { physical.read_entry(root, index) }.ok()
    })?;
    Ok(space::Switched {
        root,
        dropped: kept.dropped,
        checked: space::POINTS as u64,
        frames,
    })
}

/// Looks every point up under `root`, the top-level table in CR3.
fn lookups(
    physical: &physical::Physical,
    root: u64,
    points: &[space::Point; space::POINTS],
) -> Result<[space::Found; space::POINTS], space::SpaceError> {
    // SAFETY: only for `translate` from `root`, the top-level table in CR3:
    // the boot stage's before the switch, the kernel's after, whose tables
    // below are the boot stage's and the firmware's, all in memory the map
    // covers, proved.
    let mut tables = unsafe { physical::Tables::new(physical) };
    let mut found = [None; space::POINTS];
    for (slot, point) in found.iter_mut().zip(points) {
        *slot = bismuth_paging::translate(&mut tables, root, point.address);
    }
    match tables.outside {
        Some(outside) => Err(space::SpaceError::OutsideMap(outside.physical)),
        None => Ok(found),
    }
}

/// Maps the local interrupt controller at `lapic`, as the ACPI tables give
/// it, into the device area of the kernel's table `root`, checks the
/// mapping and reads the controller's version register, and prints
/// `BISMUTH KERNEL DEVICE ...`. On a failure prints its error line and
/// stops.
fn map_lapic(
    memory: &mut Memory,
    root: u64,
    area: &mut space::DeviceArea,
    physical: &physical::Physical,
    lapic: u64,
    serial: &serial::Com1,
) -> device::Registers {
    match lapic_device(memory, root, area, physical, lapic) {
        Ok((registers, report)) => {
            print_line(serial, &space::device_line(&report));
            registers
        }
        Err(error) => {
            print_line(serial, &space::device_error_line(error));
            stop_failed()
        }
    }
}

/// The local interrupt controller's registers: one page, the 4 KiB its
/// registers take (SDM vol. 3A, "Local APIC Register Address Map").
const LAPIC_BYTES: u64 = 4096;

/// The work of [`map_lapic`]: the page attribute table's entry 3 must be
/// uncached; the mapping; each page looked up uncached, writable and not
/// executable where it was mapped to; the version register read.
fn lapic_device(
    memory: &mut Memory,
    root: u64,
    area: &mut space::DeviceArea,
    physical: &physical::Physical,
    lapic: u64,
) -> Result<(device::Registers, space::DeviceReport), space::DeviceError> {
    let pat = cpu::pat();
    space::check_pat(pat)?;
    let (registers, frames) = map_checked(memory, root, area, physical, lapic, LAPIC_BYTES)?;
    // SAFETY: offset 0x30 of the local interrupt controller is its version
    // register, 32 bits, read-only, and reading it changes nothing (SDM
    // vol. 3A, "Local APIC Version Register"); nothing else in the kernel
    // drives the controller yet.
    let register = unsafe { registers.read_u32(bismuth_apic::local::VERSION as u64) }?;
    let report = space::DeviceReport {
        physical: lapic,
        address: registers.address(),
        register,
        pat,
        frames,
        in_use: memory.tracker.counts().in_use,
    };
    Ok((registers, report))
}

/// Maps the `length` bytes of device memory at `start` into the device
/// area of the kernel's table `root`, then looks each page up again from
/// `root`: uncached, writable and not executable where it was mapped to.
/// Returns the registers and the table frames the mapping took.
fn map_checked(
    memory: &mut Memory,
    root: u64,
    area: &mut space::DeviceArea,
    physical: &physical::Physical,
    start: u64,
    length: u64,
) -> Result<(device::Registers, u64), space::DeviceError> {
    // SAFETY: the regions are the kernel's copy and the map was proved.
    let mut tables = unsafe {
        physical::OwnTables::new(
            physical,
            &mut memory.tracker,
            &mut memory.tables,
            memory.regions.regions(),
        )
    };
    let registers = device::map(
        &mut tables,
        root,
        area,
        memory.regions.regions(),
        physical.reach(),
        start,
        length,
    )?;
    let frames = tables.taken;
    let planned = *registers.planned();
    // SAFETY: only for `translate_caching` from `root`, the top-level table
    // in CR3, whose tables are the kernel's and the boot stage's, in
    // memory the map covers.
    let mut reader = unsafe { physical::Tables::new(physical) };
    for offset in (0..planned.length).step_by(bismuth_handoff::PAGE_SIZE as usize) {
        let found =
            bismuth_paging::translate_caching(&mut reader, root, planned.virtual_start + offset);
        if reader.outside.is_some() {
            return Err(space::DeviceError::NotAsMapped(
                planned.virtual_start + offset,
            ));
        }
        space::check_mapped(&planned, offset, found)?;
    }
    Ok((registers, frames))
}

/// Prints the line for a device mapping or register access that failed,
/// and stops.
fn device_failed(serial: &serial::Com1, error: space::DeviceError) -> ! {
    print_line(serial, &space::device_error_line(error));
    stop_failed()
}

/// Sets up the interrupt controllers and the timer and prints their lines
/// (`docs/kernel.md`, "The interrupt controllers", "Calibrating the timer"):
/// the legacy controllers moved and masked if the MADT has them; the local
/// controller at `lapic`; every I/O controller mapped and masked; the
/// reference clock; the calibration and the ticks, with how deep the stack
/// went meanwhile; returns the reference clock, kept for later waits. On a
/// failure prints its error line and stops.
fn start_timer(
    memory: &mut Memory,
    root: u64,
    area: &mut space::DeviceArea,
    physical: &physical::Physical,
    lapic: &device::Registers,
    tables: &acpi::Tables,
    serial: &serial::Com1,
) -> controllers::Timekeeper {
    let fail = |failure: controllers::Failure| -> ! {
        match failure {
            controllers::Failure::Interrupts(error) => {
                print_line(serial, &timing::interrupt_error_line(error));
            }
            controllers::Failure::Timer(error) => {
                print_line(serial, &timing::timer_error_line(error));
            }
            controllers::Failure::Device(error) => device_failed(serial, error),
        }
        stop_failed()
    };
    let masks = if tables.summary.legacy {
        match controllers::mask_legacy() {
            Ok(masks) => Some(masks),
            Err(error) => fail(error.into()),
        }
    } else {
        None
    };
    print_line(serial, &timing::pic_line(masks));
    // SAFETY: `lapic` is the mapping `map_lapic` made of the address the
    // ACPI tables give for the local controller, which `local` checks
    // against `IA32_APIC_BASE` before writing anything; interrupts are off
    // (the entry check refused them on, and nothing has turned them on),
    // the kernel's interrupt table is loaded (`takeover::run`), and nothing
    // else in the kernel drives the controller.
    match unsafe { controllers::local(lapic, &tables.madt, tables.summary.local) } {
        Ok(report) => print_line(serial, &timing::local_line(&report)),
        Err(failure) => fail(failure),
    }
    let mut map = |start: u64, length: u64| {
        map_checked(memory, root, area, physical, start, length).map(|(registers, _)| registers)
    };
    for controller in timing::io_controllers(&tables.madt) {
        // SAFETY: the address is one the MADT lists for an I/O interrupt
        // controller, and `map` is `map_checked`, which maps it as an
        // uncached device and checks the mapping; nothing else drives it.
        match unsafe { controllers::io_controller(controller, &mut map) } {
            Ok(io) => print_line(
                serial,
                &timing::io_line(&io.controller, io.version, io.inputs, io.masked),
            ),
            Err(failure) => fail(failure),
        }
    }
    refused_hpet(serial, &tables.hpet);
    // SAFETY: the table is the firmware's HPET table as the ACPI reading
    // found and its reader accepted it, so its base, once checked, is the
    // HPET's; `map` is `map_checked`, as above; nothing else in the kernel
    // drives the HPET or the interval timer's channel 2 and port 61h;
    // interrupts are off.
    let mut reference = match unsafe { controllers::reference(tables.hpet.accepted(), &mut map) } {
        Ok(reference) => reference,
        Err(failure) => fail(failure),
    };
    if let Some(reason) = reference.fallback {
        print_line(serial, &timing::fallback_line(reason));
    }
    print_line(serial, &timing::clock_line(&reference.report()));
    // How deep the calibration and the ticks take the stack, interrupt
    // frames included: interrupts are off here, so nothing is below the
    // stack pointer when it is marked.
    cpu::mark_stack();
    // SAFETY: `lapic` is the controller `local` set up, `reference` the
    // clock `reference` gave; interrupts are off, and every other maskable
    // source is masked: the legacy controllers (or there are none), every
    // I/O controller's inputs, LINT0 (unless an NMI entry names it), the
    // error and other local entries, and the HPET's timers.
    let ticked = unsafe {
        controllers::calibrate_and_tick(lapic, &reference, cfg!(feature = "timer-masked"))
    };
    let stack = cpu::stack_used();
    match ticked {
        Ok(mut report) => {
            report.stack = stack;
            print_line(serial, &timing::timer_line(&report));
            if cfg!(feature = "fault-interrupts-on") {
                // SAFETY: after `calibrate_and_tick` succeeded on `lapic`,
                // with every other source still masked.
                let left = unsafe { controllers::leave_running(lapic, report.count) };
                if let Err(error) = left {
                    device_failed(serial, error);
                }
            }
        }
        Err(failure) => fail(failure),
    }
    reference.keep()
}

/// Plans the frame tracker from the hand-off's regions, lends the block
/// the plan places, copies the regions into it and builds the tracker in
/// the rest. With `frames-no-room`, every usable region is cut to 4 pages
/// first, for the boot test. Runs at most once: a second call is refused
/// before anything is lent. `tables`, the record of table frames, goes
/// into the result.
fn track_frames(
    read: &bismuth_handoff::Handoff,
    physical: &physical::Physical,
    tables: &'static mut frames::TableFrames,
) -> Result<Memory, frames::FramesError> {
    let setup = frames::setup().ok_or(frames::FramesError::Again)?;
    let cut = cfg!(feature = "frames-no-room");
    let regions = || {
        read.regions()
            .map(move |region| if cut { frames::cut(region, 4) } else { region })
    };
    let plan = frames::plan(regions)?;
    let lend = |refused: physical::Lend| {
        let (physical::Lend::Unaligned(at)
        | physical::Lend::Outside(at)
        | physical::Lend::NotUsable(at)) = refused;
        frames::FramesError::NotLent(at)
    };
    // SAFETY: `regions` are the hand-off's (with `frames-no-room`, cut
    // shorter, so still only usable memory), and the map was proved before
    // the ACPI reading. This is reached at most once: `frames::setup` gave
    // `setup`, which it gives once for as long as the kernel runs (an
    // atomic flag), so no second slice of the block is ever made here. The
    // block is the start of a range the plan gives the tracker, which does
    // not exist yet, so nothing has been handed out from it; nothing else
    // in the kernel touches usable memory (the proof's write test put back
    // what it found and is over). From here the block is the tracker's
    // bitmap and the copy of the regions, its frames in use in the tracker
    // and allocated with no token, so nothing lends them again: the
    // kernel's lenders lend a frame only for its token (`LeakMemory`,
    // which also refuses any frame in the block) or for a table frame
    // whose token the record of table frames keeps (`physical::OwnTables`).
    // It is never given back, and the map is permanent, so `'static`.
    let block: &'static mut [u64] =
        unsafe { physical.usable_words(regions(), plan.block, plan.block_words()) }
            .map_err(lend)?;
    let (copy, bitmap) = block
        .split_at_mut_checked(plan.region_words() as usize)
        .ok_or(frames::FramesError::NotLent(plan.block))?;
    let copied = frames::Copied::store(regions(), copy)?;
    let tracker = frames::build(setup, &plan, copied.regions(), bitmap)?;
    Ok(Memory {
        tracker,
        tables: TablesLoan(tables),
        regions: copied,
        plan,
    })
}

/// The frames the leak test writes, lent one at a time through the map,
/// each only for its token, and only inside what the tracker covers and
/// never in the block.
struct LeakMemory<'a> {
    physical: &'a physical::Physical,
    regions: frames::Copied<'static>,
    plan: frames::Plan,
}

impl frames::FrameMemory for LeakMemory<'_> {
    fn frame<'f>(
        &'f mut self,
        frame: &'f mut frames::Frame,
    ) -> Option<&'f mut [u64; frames::FRAME_WORDS]> {
        let address = frame.address();
        if !frames::lendable(&self.plan, address) {
            return None;
        }
        // SAFETY: the regions are the kernel's copy of the hand-off's and
        // the map is proved. `frame` is the frame's only token: the kernel
        // has one tracker (`frames::setup` lets one be built), and a token
        // is made only when it hands the frame out (`Frames::allocate`) and
        // is consumed when the frame is freed. The leak test's chain makes
        // a token again only for a frame whose token it took and has not
        // given back: the address is read from a frame's memory, but it is
        // followed only if the chain's own record and the order it took
        // the frames in say so; so nothing else lends this frame.
        // The block's frames were never given a token, and the table
        // frames' tokens are in the record of table frames for good. Should
        // a token be wrong all the same, the check above
        // (`frames::lendable`, tested at each edge) keeps the loan inside
        // what the tracker covers and out of the block, so never frame 0 or
        // the bitmap. The slice lives only as long as the token
        // is borrowed here; `usable_words` checks the frame is usable memory
        // inside the reach.
        let words: &mut [u64] = unsafe {
            self.physical
                .usable_words(self.regions.regions(), address, 512)
        }
        .ok()?;
        words.try_into().ok()
    }
}

#[panic_handler]
fn panic(_info: &PanicInfo) -> ! {
    // Interrupts off first, so no tick lands while the line is printed.
    cpu::disable_interrupts();
    serial::Com1::init().write_str(PANIC_MESSAGE);
    stop_failed()
}

/// Stops after a failure, interrupts turned off first so that the halt
/// lasts instead of waking for every tick: with `qemu-exit`, QEMU exits
/// with the kernel's failure code.
fn stop_failed() -> ! {
    cpu::disable_interrupts();
    #[cfg(feature = "qemu-exit")]
    port::qemu_exit(port::KERNEL_FAILURE);
    cpu::halt_forever()
}
