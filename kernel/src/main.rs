//! Bismuth's kernel.
//!
//! The boot stage maps this ELF file at its addresses, gives it a stack and
//! jumps to its entry point, the stub `cpu::_start`; the state it is entered
//! in is written down in `docs/boot.md`, "How the kernel is entered". The
//! kernel checks what of that state it can, loads its own descriptor tables
//! in place of the firmware's, reads the hand-off structure the boot stage
//! left it, prints what it was told, proves the map of physical memory from
//! its own side and prints what it found, reads the ACPI tables through the
//! map and prints what interrupt hardware they describe, then one more line
//! on the serial port, and stops.

#![no_std]
#![no_main]

mod acpi;
mod cpu;
mod deliberate;
mod entry;
mod fault;
mod frames;
mod handoff;
mod load;
mod physical;
mod port;
mod proof;
mod serial;
mod takeover;
mod vectors;

use core::panic::PanicInfo;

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
    });
    // The ACPI tables, through the map, after the deliberate faults so that
    // a fault scenario does not depend on them. Without them the next steps
    // (the interrupt controllers) cannot be taken, so an error stops the
    // kernel like the others.
    let memory = AcpiMemory {
        read: &read,
        physical: &physical,
    };
    match acpi::read(&read, &memory) {
        Ok(summary) => serial.write_str(acpi::summary_line(&summary).as_str()),
        Err(error) => {
            serial.write_str(acpi::error_line(&error).as_str());
            serial.write_str("\n");
            stop_failed();
        }
    }
    serial.write_str("\n");
    // The free memory, kept here for as long as the kernel runs: this
    // function never returns. Later steps borrow it to allocate.
    let _memory = free_memory(&read, &physical, &serial);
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
/// through the map (`frames::plan` says where), marked in use for good.
struct Memory {
    tracker: bismuth_frames::Tracker<'static>,
    regions: frames::Copied<'static>,
    plan: frames::Plan,
}

/// The start of the line printed when the kernel cannot track its memory.
const FRAMES_ERROR: &str = "BISMUTH KERNEL FRAMES ERROR: ";
/// The start of the line printed when the leak test fails.
const LEAK_ERROR: &str = "BISMUTH KERNEL LEAK TEST ERROR: ";

/// Sets up the frame tracker and prints `BISMUTH KERNEL FRAMES ...`, then
/// runs the leak test and prints `BISMUTH KERNEL LEAK TEST ...`; on any
/// failure prints its error line and stops.
fn free_memory(
    read: &bismuth_handoff::Handoff,
    physical: &physical::Physical,
    serial: &serial::Com1,
) -> Memory {
    let fail = |start: &str, (text, value): (&str, Option<frames::Value>)| -> ! {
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
    };
    let mut memory = match track_frames(read, physical) {
        Ok(memory) => memory,
        Err(error) => fail(FRAMES_ERROR, frames::reason(error)),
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
        Err(error) => fail(LEAK_ERROR, frames::leak_reason(error)),
    }
    memory
}

/// Plans the frame tracker from the hand-off's regions, lends the block
/// the plan places, copies the regions into it and builds the tracker in
/// the rest. With `frames-no-room`, every usable region is cut to 4 pages
/// first, for the boot test.
fn track_frames(
    read: &bismuth_handoff::Handoff,
    physical: &physical::Physical,
) -> Result<Memory, frames::FramesError> {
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
    // the ACPI reading. This runs once, from `free_memory`, which
    // `kernel_main` calls once. The block is the start of a range the plan gives the
    // tracker, which does not exist yet, so nothing has been handed out from
    // it; nothing else in the kernel touches usable memory (the proof's
    // write test put back what it found and is over). From here the block is
    // the tracker's bitmap and the copy of the regions, its frames in use
    // in the tracker, so it is never lent again: `LeakMemory` refuses it.
    // It is never given back, and the map is permanent, so `'static`.
    let block: &'static mut [u64] =
        unsafe { physical.usable_words(regions(), plan.block, plan.block_words()) }
            .map_err(lend)?;
    let (copy, bitmap) = block
        .split_at_mut_checked(plan.region_words() as usize)
        .ok_or(frames::FramesError::NotLent(plan.block))?;
    let copied = frames::Copied::store(regions(), copy)?;
    let tracker = frames::build(&plan, copied.regions(), bitmap)?;
    Ok(Memory {
        tracker,
        regions: copied,
        plan,
    })
}

/// The frames the leak test writes, lent one at a time through the map,
/// only inside what the tracker covers and never in the block.
struct LeakMemory<'a> {
    physical: &'a physical::Physical,
    regions: frames::Copied<'static>,
    plan: frames::Plan,
}

impl frames::FrameMemory for LeakMemory<'_> {
    fn frame(&mut self, address: u64) -> Option<&mut [u64; frames::FRAME_WORDS]> {
        let page = bismuth_handoff::PAGE_SIZE;
        let covered = self.plan.base..self.plan.base + self.plan.covered * page;
        let block = self.plan.block..self.plan.block + self.plan.block_pages * page;
        if !covered.contains(&address) || block.contains(&address) {
            return None;
        }
        // SAFETY: the regions are the kernel's copy of the hand-off's and
        // the map is proved. The leak test asks only for frames the tracker
        // has just handed it and that it has not freed yet: the address
        // came from `allocate`, or is a link it wrote itself into such a
        // frame. Inside what the tracker covers and outside the block, so
        // not the bitmap or the copy; `usable_words` checks it is usable.
        // Nothing else in the kernel touches it, and the slice lives only
        // while `self` is borrowed: the test is done with it before it asks
        // for the next.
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
    serial::Com1::init().write_str(PANIC_MESSAGE);
    stop_failed()
}

/// Stops after a failure: with `qemu-exit`, QEMU exits with the kernel's
/// failure code.
fn stop_failed() -> ! {
    #[cfg(feature = "qemu-exit")]
    port::qemu_exit(port::KERNEL_FAILURE);
    cpu::halt_forever()
}
