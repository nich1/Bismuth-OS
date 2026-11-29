//! Bismuth's first boot stage.
//!
//! The firmware (UEFI) loads this program from the boot disk and calls
//! [`efi_main`]. It writes one line to the serial port and one to the
//! firmware console, reads the kernel file from the disk it was loaded from
//! and checks it with the ELF reader, copies its segments into memory, gives
//! them their kernel addresses in new address tables along with a stack and
//! the map of all physical memory, reads the memory map and ends the
//! firmware's boot services, builds the
//! hand-off structure from the map, reports each step on the serial port,
//! then jumps to the kernel with the structure's address. On a failure it
//! stops instead. See `docs/boot.md`.

#![no_std]
#![no_main]

mod cpu;
mod display;
mod handoff;
mod leave;
mod load;
mod map;
mod memory;
mod physical;
mod port;
mod report;
mod serial;
mod uefi;

use core::arch::asm;
use core::panic::PanicInfo;

use bismuth_elf::Elf;
use bismuth_elf::place::{HANDOFF_ADDRESS, STACK_PAGES, STACK_TOP};
use bismuth_handoff::{Kind, PhysicalMap};
use report::{Failure, Step};

/// The line the automated boot test looks for on the serial port.
const BOOT_MESSAGE: &str = "BISMUTH BOOT OK\n";

/// Where the kernel file is on the boot disk.
const KERNEL_PATH: uefi::FilePath<24> = uefi::FilePath::new(r"\EFI\BISMUTH\KERNEL.ELF");

/// The largest kernel file accepted, 64 MiB: far more than a kernel needs,
/// small enough to fit in the memory of any machine that could run it.
const KERNEL_LIMIT: u64 = 64 * 1024 * 1024;

/// Entry point. The firmware calls this once, with boot services running.
///
/// # Safety
///
/// Only UEFI firmware may call this, passing the system table pointer the
/// UEFI specification defines for a loaded program's entry point.
#[unsafe(no_mangle)]
pub unsafe extern "efiapi" fn efi_main(
    image: uefi::Handle,
    system_table: *mut uefi::SystemTable,
) -> uefi::Status {
    let serial = serial::Com1::init();
    serial.write_str(BOOT_MESSAGE);

    // SAFETY: by this function's contract, `system_table` is the pointer the
    // firmware handed to the entry point, and boot services are still running.
    let console = unsafe { uefi::Console::from_system_table(system_table) };
    if let Some(console) = &console {
        console.write_str("Bismuth boot stage reached.\n");
    }

    // SAFETY: as above, and `image` is the handle the firmware passed with
    // it. Boot services stay running: nothing here exits them.
    let boot_services = unsafe { uefi::BootServices::from_system_table(image, system_table) };
    // The ACPI root pointer's address, from the firmware's configuration
    // table while boot services run, for the hand-off. None is not a
    // failure here: the kernel reports it. The test features put no
    // address, one at 2 GiB (past the map's reach with 256 MiB, in the
    // 2 GiB below 4 GiB that hold no memory with 5 GiB) or one at 640 KiB,
    // which the memory map does not list, in its place.
    // SAFETY: as above, and boot services are still running.
    let found = unsafe { uefi::acpi_root(system_table) };
    let acpi_root = if cfg!(feature = "drop-acpi-root") {
        0
    } else if cfg!(feature = "move-acpi-root") {
        0x8000_0000
    } else if cfg!(feature = "unlisted-acpi-root") {
        0xA_0000
    } else {
        found
    };
    #[cfg(feature = "damage-madt")]
    // SAFETY: boot services are running and `found` is the address the
    // firmware's configuration table gave.
    unsafe {
        damage_madt(found)
    };
    let checked = read_kernel(boot_services.as_ref());
    let line = match &checked {
        Ok((bytes, elf)) => report::ok_line(elf.entry(), elf.segments().count(), bytes.len()),
        Err(failure) => report::error_line(failure),
    };
    serial.write_str(line.as_str());
    serial.write_str("\n");

    let copied = match (&checked, &boot_services) {
        (Ok((bytes, elf)), Some(boot_services)) => {
            Some(load::Kernel::copy(boot_services, bytes, elf))
        }
        _ => None,
    };
    if let Some(copied) = &copied {
        let line = match copied {
            Ok(kernel) => {
                report::copied_line(kernel.segments().count(), kernel.pages(), kernel.sum())
            }
            Err(failure) => report::place_error_line(failure),
        };
        serial.write_str(line.as_str());
        serial.write_str("\n");
    }

    let mut placed = match (&copied, &boot_services) {
        (Some(Ok(kernel)), Some(boot_services)) => {
            Some((kernel, map::place(boot_services, kernel)))
        }
        _ => None,
    };
    if let Some((kernel, placed)) = &placed {
        let line = match placed {
            Ok(placed) => report::placed_line(
                kernel.pages(),
                placed.sum,
                placed.permissions(),
                placed.write_protect,
            ),
            Err(failure) => report::map_error_line(failure),
        };
        serial.write_str(line.as_str());
        serial.write_str("\n");
        if let Ok(placed) = placed {
            let map = placed.physical;
            let line = report::physical_line(map.base, map.reach, map.blocks, map.tables, map.sum);
            serial.write_str(line.as_str());
            serial.write_str("\n");
        }
        // A firmware service, called under the new tables.
        if let (Some(console), Ok(_)) = (&console, placed) {
            console.write_str("Bismuth kernel addresses checked.\n");
        }
    }

    // The firmware's display, while boot services still run: what its
    // Graphics Output Protocol reports of the current mode, which is left
    // as it is. None is not a failure: the kernel then prints on the serial
    // port only.
    let display = match (&placed, &boot_services) {
        (Some((_, Ok(_))), Some(boot_services)) => {
            let found = uefi::find_display(boot_services);
            serial.write_str(report::display_line(&found).as_str());
            serial.write_str("\n");
            found.display()
        }
        _ => None,
    };

    // Leaving the firmware, once everything that allocates is done (the
    // kernel's pages, its tables, its stack and the hand-off pages: any
    // allocation changes the map key) and the firmware's console has
    // printed its last line. `leave` takes the console, so it cannot be
    // used past here.
    let mut left = match (&placed, boot_services) {
        (Some((_, Ok(_))), Some(boot_services)) => {
            let left = boot_services.leave(console);
            // At once, before anything else runs: the firmware's timer and
            // handlers belong to the boot services that have just ended.
            // Not before the call, because a failed call leaves boot
            // services running, which expect interrupts as they left them.
            if left.is_ok() {
                cpu::disable_interrupts();
            }
            Some(left)
        }
        _ => None,
    };
    if let Some(left) = &left {
        let line = match left {
            Ok(left) => {
                let usable = |kind| Kind::from_firmware_type(kind) == Kind::Usable;
                let (descriptors, pages) =
                    leave::count(left.bytes, left.map.descriptor_size, usable);
                report::firmware_left_line(descriptors, pages, left.boot_services)
            }
            Err(failure) => report::exit_error_line(failure),
        };
        serial.write_str(line.as_str());
        serial.write_str("\n");
    }

    // The hand-off structure, from the saved map, written after the exit
    // into pages set aside before it. The kernel's own: each segment's
    // pages, the stack and the whole block of table frames, the map of
    // physical memory's among them.
    let built = match (&mut left, &mut placed) {
        (Some(Ok(left)), Some((kernel, Ok(placed)))) => {
            let segments = kernel
                .segments()
                .map(|loaded| (loaded.physical, loaded.pages));
            let own = [
                (placed.stack, STACK_PAGES),
                (placed.tables, placed.table_frames),
            ];
            let map = PhysicalMap {
                base: placed.physical.base,
                reach: placed.physical.reach,
            };
            let built = handoff::build(
                left.bytes,
                left.map.descriptor_size,
                segments.chain(own),
                map,
                acpi_root,
                display,
                left.space,
                placed.handoff,
            );
            #[cfg(feature = "damage-handoff")]
            if let Some(byte) = placed.handoff.first_mut() {
                *byte ^= 0xFF;
            }
            // Byte 25 is the second byte of the map's base (offset 24,
            // `docs/handoff.md`): the base moves by 4 KiB, off 2 MiB.
            #[cfg(feature = "damage-physical-map")]
            if let Some(byte) = placed.handoff.get_mut(25) {
                *byte ^= 0x10;
            }
            // Byte 28 holds bits 39 to 32 of the base: its top bit is bit
            // 39, so the base moves by 512 GiB, from top-level entry 256 to
            // 257, and still keeps the reader's rules.
            #[cfg(feature = "move-physical-map")]
            if let Some(byte) = placed.handoff.get_mut(28) {
                *byte ^= 0x80;
            }
            if let Err(failure) = &built {
                serial.write_str(report::handoff_error_line(failure).as_str());
                serial.write_str("\n");
            }
            built.is_ok()
        }
        _ => false,
    };

    if let (true, Ok((_, elf))) = (built, &checked) {
        let entry = elf.entry();
        serial.write_str(report::jump_line(entry, STACK_TOP, HANDOFF_ADDRESS).as_str());
        serial.write_str("\n");
        // SAFETY: the boot services have ended (`built` is only true after
        // `leave` and `map::place` succeeded) and nothing calls the
        // firmware any more. `map::place` succeeded, so the tables in CR3
        // map every segment of the kernel at its address with its own
        // permissions, and the placement rules put `entry` inside a
        // segment that may be run; the walk found every page where it
        // belongs. They also map the stack's pages below `STACK_TOP`, a
        // 2 MiB boundary, read and write, cleared, with the guard page
        // below them missing, and the hand-off pages read-only at
        // `HANDOFF_ADDRESS`, into which the structure has just been
        // written in full. The kernel's entry is a stub that never returns
        // (`kernel/src/cpu.rs`). Nothing of this program's runs after the
        // jump: its memory, the tables and the copied pages are the
        // kernel's from then on.
        unsafe { cpu::enter_kernel(entry, STACK_TOP, HANDOFF_ADDRESS) }
    }

    #[cfg(feature = "qemu-exit")]
    qemu_exit_failure();

    halt()
}

/// Reads the kernel file and checks it with the ELF reader. Its bytes stay
/// in memory for the rest of the boot.
fn read_kernel(
    boot_services: Option<&uefi::BootServices>,
) -> Result<(&'static [u8], Elf<'static>), Failure> {
    let boot_services = boot_services.ok_or(Failure::NoInterface(Step::BootServices))?;
    let bytes = boot_services.read_file(&KERNEL_PATH, KERNEL_LIMIT)?;
    let elf = Elf::parse(bytes).map_err(Failure::Elf)?;
    Ok((bytes, elf))
}

/// For the boot test's `damaged-madt` scenario only: flips the low bit of
/// the MADT's OEM revision (byte 24 of its header, ACPI 6.5, section
/// 5.2.6), so that its checksum fails and nothing else about it changes.
/// Finds it from the root pointer at `root` through the table of tables,
/// with the ACPI reader; does nothing if a step fails.
///
/// # Safety
///
/// Boot services must be running, so that memory is identity mapped (UEFI
/// 2.10, section 2.3.4), and `root` must be the address the firmware's
/// configuration table gave: its tables are the firmware's, in memory it
/// gave over to them, which nothing else reads or writes meanwhile.
#[cfg(feature = "damage-madt")]
unsafe fn damage_madt(root: u64) {
    use bismuth_acpi::{Header, Root, Rsdp, TableList};
    let bytes = |at: u64, length: usize| -> &'static [u8] {
        // SAFETY: by the contract the tables are identity mapped and
        // readable. Only the root pointer and the tables it leads to are
        // asked for, each with the length it states.
        unsafe { core::slice::from_raw_parts(at as *const u8, length) }
    };
    let mut length = 20;
    for _ in 0..3 {
        match Rsdp::length(bytes(root, length)) {
            Ok(wanted) if wanted > length => length = wanted,
            Ok(_) => break,
            Err(_) => return,
        }
    }
    let Ok(rsdp) = Rsdp::read(bytes(root, length)) else {
        return;
    };
    let list_at = match rsdp.root() {
        Root::Rsdt(address) => u64::from(address),
        Root::Xsdt(address) => address,
    };
    let Ok(header) = Header::read(bytes(list_at, 36)) else {
        return;
    };
    let Ok(list) = TableList::read(bytes(list_at, header.length)) else {
        return;
    };
    for address in list.addresses() {
        if Header::read(bytes(address, 36)).is_ok_and(|header| header.signature == *b"APIC") {
            let byte = (address + 24) as *mut u8;
            // SAFETY: the MADT's header is identity mapped firmware memory
            // that holds ACPI tables, which nothing else uses meanwhile; no
            // slice of it is alive here.
            unsafe { byte.write_volatile(byte.read_volatile() ^ 0x01) };
            return;
        }
    }
}

/// Tells QEMU to quit with exit code 35, so the boot test can finish: the
/// kernel could not be started. On success the kernel exits QEMU itself,
/// with codes of its own. (33, for `0x10`, was the boot stage's success
/// before it started the kernel, and is not used now.)
#[cfg(feature = "qemu-exit")]
fn qemu_exit_failure() {
    /// Port of QEMU's `isa-debug-exit` device, as configured by `xtask`.
    const DEBUG_EXIT_PORT: u16 = 0xF4;
    /// QEMU exits with `(value << 1) | 1`: 35.
    const FAILURE: u32 = 0x11;

    // SAFETY: this function only exists in the `qemu-exit` build, which the
    // boot test runs inside QEMU with the debug-exit device at this port.
    unsafe { port::write_u32(DEBUG_EXIT_PORT, FAILURE) }
}

/// Stops the processor for good, waking only to go back to sleep.
fn halt() -> ! {
    loop {
        // SAFETY: `hlt` pauses the processor until the next interrupt. UEFI
        // programs run in ring 0, where the instruction is allowed, and it
        // changes no memory or registers.
        unsafe { asm!("hlt", options(nomem, nostack, preserves_flags)) }
    }
}

#[panic_handler]
fn panic(_info: &PanicInfo) -> ! {
    serial::Com1::init().write_str("BISMUTH PANIC\n");
    halt()
}
