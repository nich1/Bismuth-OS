//! Bismuth's kernel.
//!
//! The boot stage maps this ELF file at its addresses, gives it a stack and
//! jumps to its entry point, the stub `cpu::_start`; the state it is entered
//! in is written down in `docs/boot.md`, "How the kernel is entered". The
//! kernel checks what of that state it can, loads its own descriptor tables
//! in place of the firmware's, reads the hand-off structure the boot stage
//! left it, prints what it was told, proves the map of physical memory from
//! its own side and prints what it found, then one more line on the serial
//! port, and stops.

#![no_std]
#![no_main]

mod cpu;
mod deliberate;
mod entry;
mod fault;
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
        Ok((read, map))
    });
    let (read, map) = match read {
        Ok((read, map)) => {
            let memory = entry::memory(&read);
            let mut digits = [0; 20];
            serial.write_str("BISMUTH KERNEL MEMORY regions=");
            serial.write_str(entry::decimal(memory.regions, &mut digits));
            serial.write_str(" usable=");
            serial.write_str(entry::decimal(memory.usable, &mut digits));
            serial.write_str(" kernel=");
            serial.write_str(entry::decimal(memory.kernel, &mut digits));
            serial.write_str("\n");
            (read, map)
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
    let physical = physical::Physical::new(map);
    let frame = match prove_map(&read, &physical) {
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
        hole: proof::hole(&read, physical.reach()),
    });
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
/// top-level table in CR3, read through the map, its own code must lead to
/// memory the hand-off lists as the kernel's, run but not written, and the
/// map's address of a free page to that page, read and written but not
/// run; the address at the end of the map's reach must not be mapped; the
/// tables under the map are counted; and a pattern written to the free page
/// through the map must read back, then what was there is put back.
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
    // map covers.
    let mut tables = unsafe { physical::Tables::new(physical) };
    let code = kernel_main as extern "sysv64" fn(u64, u64, u64) -> ! as usize as u64;
    let found = bismuth_paging::translate(&mut tables, root, code);
    proof::check_code(read, code, found)?;
    let frame = proof::free_frame(read).ok_or(ProofError::NoFreeFrame)?;
    let address = physical.address(frame, 4096).map_err(outside)?;
    let found = bismuth_paging::translate(&mut tables, root, address);
    proof::check_lookup(physical.base(), frame, found)?;
    if let Some(end) = physical.base().checked_add(physical.reach())
        && bismuth_paging::translate(&mut tables, root, end).is_some()
    {
        return Err(ProofError::PastReach(end));
    }
    if let Some(outside) = tables.outside {
        return Err(ProofError::OutsideMap(outside.physical));
    }
    let (tables, blocks) = proof::count(physical.base(), root, |table, index| {
        // SAFETY: the count reads `root`, the top-level table in CR3, and
        // the tables its map entry leads to: the boot stage's, which the
        // processor uses, in loader memory the map covers.
        unsafe { physical.read_entry(table, index) }.ok()
    })?;
    proof::write_test(
        frame,
        // SAFETY: `frame` is the last page of a usable region: free memory
        // the firmware gave up, which nothing else uses, inside the reach
        // (the reader holds usable regions to it), mapped writable through
        // the map as `check_lookup` just found. Every access is aligned and
        // inside its 4 KiB, and the test puts back what was there.
        |at| unsafe { physical.read_u64(at) }.unwrap_or(0),
        |at, value| {
            // SAFETY: as for the read just above.
            let _ = unsafe { physical.write_u64(at, value) };
        },
    )?;
    Ok(Proved {
        blocks,
        tables,
        frame,
    })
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
