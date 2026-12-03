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
    // 2 GiB below 4 GiB that hold no memory with 5 GiB), one at 640 KiB
    // in the unlisted legacy hole, or one at 4 KiB in mapped usable RAM.
    // SAFETY: as above, and boot services are still running.
    let found = unsafe { uefi::acpi_root(system_table) };
    let acpi_root = if cfg!(feature = "drop-acpi-root") {
        0
    } else if cfg!(feature = "move-acpi-root") {
        0x8000_0000
    } else if cfg!(feature = "unlisted-acpi-root") {
        0xA_0000
    } else if cfg!(feature = "ram-acpi-root") {
        0x1000
    } else {
        found
    };
    #[cfg(feature = "damage-madt")]
    // SAFETY: boot services are running and `found` is the address the
    // firmware's configuration table gave.
    unsafe {
        damage_table(found, *b"APIC")
    };
    #[cfg(feature = "damage-mcfg")]
    // SAFETY: as for `damage-madt`.
    unsafe {
        damage_table(found, *b"MCFG")
    };
    #[cfg(feature = "damage-hpet")]
    // SAFETY: as for `damage-madt`.
    unsafe {
        damage_table(found, *b"HPET")
    };
    #[cfg(feature = "damage-madt-copy")]
    // SAFETY: as for `damage-madt`. The first listed table, which the copy
    // is written over (QEMU's FADT), is read afterwards by the kernel, as
    // a MADT, which is what the feature is for; nothing in the boot stage
    // or the kernel reads a FADT. That the firmware does not read it again
    // before the kernel runs is not established; under QEMU the boot is
    // normal. A test feature only, never in a normal build.
    unsafe {
        damage_madt_copy(found)
    };
    #[cfg(feature = "move-listed-table")]
    // SAFETY: as for `damage-madt`.
    unsafe {
        move_listed_table(found)
    };
    #[cfg(feature = "unreadable-tables")]
    // SAFETY: boot services are running and `found` is the address the
    // firmware's configuration table gave. The new table of tables is
    // written over the first listed table (QEMU's FACP), and the root
    // pointer is made to name it: the kernel reads that memory afterwards
    // as the table of tables, which is what the feature is for, and
    // nothing in the boot stage or the kernel reads it as a FACP. That the
    // firmware reads neither it nor the root pointer again before the
    // kernel runs is not established; under QEMU the boot is normal. A
    // test feature only, never in a normal build.
    unsafe {
        unreadable_tables(found)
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
                (!cfg!(feature = "legacy-handoff")).then_some((map, acpi_root, display)),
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

/// For the boot test's ACPI scenarios only: the bytes from `at`, `length`
/// of them.
///
/// # Safety
///
/// As for [`table_of_tables`], and only the root pointer and the tables it
/// leads to may be asked for, each with the length it states.
#[cfg(any(
    feature = "damage-madt",
    feature = "move-listed-table",
    feature = "damage-mcfg",
    feature = "damage-hpet",
    feature = "damage-madt-copy",
    feature = "unreadable-tables"
))]
unsafe fn firmware_bytes(at: u64, length: usize) -> &'static [u8] {
    // SAFETY: by the contract the tables are identity mapped and readable,
    // and nothing writes them while the slice lives.
    unsafe { core::slice::from_raw_parts(at as *const u8, length) }
}

/// For the boot test's ACPI scenarios only: the address and length of the
/// table of tables the root pointer at `root` names, and the table read
/// with the ACPI reader, or `None` if a step fails.
///
/// # Safety
///
/// Boot services must be running, so that memory is identity mapped (UEFI
/// 2.10, section 2.3.4), and `root` must be the address the firmware's
/// configuration table gave: its tables are the firmware's, in memory it
/// gave over to them, which nothing else reads or writes meanwhile.
#[cfg(any(
    feature = "damage-madt",
    feature = "move-listed-table",
    feature = "damage-mcfg",
    feature = "damage-hpet",
    feature = "damage-madt-copy",
    feature = "unreadable-tables"
))]
unsafe fn table_of_tables(root: u64) -> Option<(u64, usize, bismuth_acpi::TableList<'static>)> {
    use bismuth_acpi::{Header, Root, Rsdp, TableList};
    // SAFETY: by this function's contract; only the root pointer and the
    // table it names are asked for, each with the length it states.
    let bytes = |at: u64, length: usize| unsafe { firmware_bytes(at, length) };
    let mut length = 20;
    for _ in 0..3 {
        match Rsdp::length(bytes(root, length)) {
            Ok(wanted) if wanted > length => length = wanted,
            Ok(_) => break,
            Err(_) => return None,
        }
    }
    let rsdp = Rsdp::read(bytes(root, length)).ok()?;
    let list_at = match rsdp.root() {
        Root::Rsdt(address) => u64::from(address),
        Root::Xsdt(address) => address,
    };
    let header = Header::read(bytes(list_at, 36)).ok()?;
    let list = TableList::read(bytes(list_at, header.length)).ok()?;
    Some((list_at, header.length, list))
}

/// For the boot test's `listed-table-skipped` scenario only: points the
/// first entry of the table of tables at 640 KiB, in the legacy hole the
/// memory map does not list, and sets the table's checksum byte (9, ACPI
/// 6.5, section 5.2.6) so that it still sums to zero. The entries start at
/// byte 36, 4 bytes each in an RSDT and 8 in an XSDT (sections 5.2.7 and
/// 5.2.8). Does nothing if a step fails or nothing is listed.
///
/// # Safety
///
/// As for [`table_of_tables`].
#[cfg(feature = "move-listed-table")]
unsafe fn move_listed_table(root: u64) {
    /// The legacy hole: listed by no memory map, in a block that holds
    /// usable memory.
    const HOLE: u64 = 0xA_0000;
    // SAFETY: by this function's contract.
    let Some((list_at, length, list)) = (unsafe { table_of_tables(root) }) else {
        return;
    };
    if list.addresses().next().is_none() {
        return;
    }
    let size = if list.is_extended() { 8 } else { 4 };
    // `list` and the bytes it lends are not used from here on.
    let entry = (list_at + 36) as *mut u8;
    let checksum = (list_at + 9) as *mut u8;
    // SAFETY: the first entry and the checksum byte lie inside the table of
    // tables' `length` bytes, which are identity mapped firmware memory
    // holding ACPI tables that nothing else uses meanwhile.
    unsafe {
        for (offset, byte) in HOLE.to_le_bytes().iter().take(size).enumerate() {
            entry.add(offset).write_volatile(*byte);
        }
        checksum.write_volatile(0);
        let sum = (0..length).fold(0u8, |sum, at| {
            sum.wrapping_add(((list_at as usize + at) as *const u8).read_volatile())
        });
        checksum.write_volatile(sum.wrapping_neg());
    }
}

/// For the boot test's `damaged-madt`, `mcfg-refused` and `hpet-refused`
/// scenarios only:
/// flips the low bit of the OEM revision (byte 24 of its header, ACPI 6.5,
/// section 5.2.6) of the first listed table whose signature is
/// `signature`, so that its checksum fails and nothing else about it
/// changes. Finds it from the root pointer at `root` through the table of
/// tables, with the ACPI reader; does nothing if a step fails.
///
/// # Safety
///
/// As for [`table_of_tables`].
#[cfg(any(
    feature = "damage-madt",
    feature = "damage-mcfg",
    feature = "damage-hpet"
))]
unsafe fn damage_table(root: u64, signature: [u8; 4]) {
    use bismuth_acpi::Header;
    // SAFETY: by this function's contract.
    let Some((_, _, list)) = (unsafe { table_of_tables(root) }) else {
        return;
    };
    // SAFETY: as above; the listed tables' headers, 36 bytes each.
    let bytes = |at: u64, length: usize| unsafe { firmware_bytes(at, length) };
    for address in list.addresses() {
        if Header::read(bytes(address, 36)).is_ok_and(|header| header.signature == signature) {
            let byte = (address + 24) as *mut u8;
            // SAFETY: the table's header is identity mapped firmware memory
            // that holds ACPI tables, which nothing else uses meanwhile; no
            // slice of it is alive here.
            unsafe { byte.write_volatile(byte.read_volatile() ^ 0x01) };
            return;
        }
    }
}

/// For the boot test's `madt-copy-refused` scenario only: writes a copy of
/// the first listed MADT over the table the table of tables lists first,
/// with the low bit of the copy's OEM revision (byte 24 of its header,
/// ACPI 6.5, section 5.2.6) flipped so that its checksum fails. The table
/// of tables is not changed, so it then lists that damaged MADT first and
/// the good one after it. Does nothing if a step fails, if the first table
/// is the MADT, or if it is shorter than the MADT (on QEMU it is the FACP,
/// 244 bytes, against the MADT's 120).
///
/// # Safety
///
/// As for [`table_of_tables`]; and nothing may read the first listed table
/// afterwards but the kernel, which does not need it (on QEMU the FACP).
#[cfg(feature = "damage-madt-copy")]
unsafe fn damage_madt_copy(root: u64) {
    use bismuth_acpi::Header;
    // SAFETY: by this function's contract.
    let Some((_, _, list)) = (unsafe { table_of_tables(root) }) else {
        return;
    };
    // SAFETY: as above; the listed tables' headers, 36 bytes each.
    let header = |at: u64| Header::read(unsafe { firmware_bytes(at, 36) }).ok();
    let Some(first) = list.addresses().next() else {
        return;
    };
    let Some(madt) = list
        .addresses()
        .find(|&at| header(at).is_some_and(|h| h.signature == *b"APIC"))
    else {
        return;
    };
    let (Some(first_header), Some(madt_header)) = (header(first), header(madt)) else {
        return;
    };
    if first == madt || first_header.length < madt_header.length {
        return;
    }
    let (from, to) = (madt as *const u8, first as *mut u8);
    // SAFETY: both tables are identity mapped firmware memory that holds
    // ACPI tables, which nothing else uses meanwhile; the MADT's stated
    // length is read from it and as many bytes are written into the first
    // table, which states at least that length, so nothing is written past
    // it (two tables that overlapped would only garble the copy); no slice
    // of either is alive here.
    unsafe {
        for offset in 0..madt_header.length {
            to.add(offset)
                .write_volatile(from.add(offset).read_volatile());
        }
        let byte = to.add(24);
        byte.write_volatile(byte.read_volatile() ^ 0x01);
    }
}

/// For the boot test's `skip-lines-limited` scenario only: writes a new
/// table of tables over the table the XSDT lists first (QEMU's FACP, 244
/// bytes), and points the root pointer at it: the XSDT's header, then
/// [`UNREADABLE`] entries naming 640 KiB, in the legacy hole the memory map
/// does not list, then the XSDT's other entries, every one but the first,
/// in order. So the kernel must skip more tables than it gives lines to.
/// The header's length (byte 4) and checksum (byte 9) are set for the new
/// table (ACPI 6.5, section 5.2.6), its entries are 8 bytes each from byte
/// 36 (section 5.2.8), and the root pointer's XSDT address (byte 24) and
/// extended checksum (byte 32, over the length at byte 20) are set again
/// (section 5.2.5.3); its first checksum covers only its first 20 bytes,
/// which do not change. Does nothing if a step fails, if the table of
/// tables is an RSDT, if it lists more than 16 tables, or if the first
/// listed table is too short to hold the new one.
///
/// # Safety
///
/// As for [`table_of_tables`], and nothing may read the first listed table
/// as what it was afterwards: its memory becomes the table of tables the
/// root pointer names, which the kernel then reads. Nothing but the kernel
/// may read the root pointer afterwards either.
#[cfg(feature = "unreadable-tables")]
unsafe fn unreadable_tables(root: u64) {
    use bismuth_acpi::Header;
    /// The legacy hole: listed by no memory map, in a block that holds
    /// usable memory.
    const HOLE: u64 = 0xA_0000;
    /// How many entries name it: one more than the kernel gives lines to.
    const UNREADABLE: usize = 9;
    // SAFETY: by this function's contract.
    let Some((list_at, _, list)) = (unsafe { table_of_tables(root) }) else {
        return;
    };
    if !list.is_extended() {
        return;
    }
    let mut kept = [0u64; 16];
    let mut count = 0;
    for address in list.addresses() {
        if count == kept.len() {
            return;
        }
        kept[count] = address;
        count += 1;
    }
    let Some((&first, others)) = kept[..count].split_first() else {
        return;
    };
    let length = 36 + 8 * (UNREADABLE + others.len());
    // SAFETY: as above; the first listed table's header, 36 bytes.
    let Ok(header) = Header::read(unsafe { firmware_bytes(first, 36) }) else {
        return;
    };
    if first == list_at || header.length < length {
        return;
    }
    // `list` and the bytes it lends are not used from here on.
    let (from, to) = (list_at as *const u8, first as *mut u8);
    let pointer = root as *mut u8;
    // SAFETY: the first listed table and the root pointer are identity
    // mapped firmware memory that holds ACPI tables, which nothing else uses
    // meanwhile; `length` bytes are written into the first table, which
    // states at least that length, and only bytes 24 to 32 of the root
    // pointer, which `table_of_tables` read as a revision 2 one, 36 bytes
    // or more, since it names an XSDT; no slice of either is alive here.
    unsafe {
        for offset in 0..36 {
            to.add(offset)
                .write_volatile(from.add(offset).read_volatile());
        }
        for (offset, byte) in (length as u32).to_le_bytes().iter().enumerate() {
            to.add(4 + offset).write_volatile(*byte);
        }
        let entries = core::iter::repeat_n(HOLE, UNREADABLE).chain(others.iter().copied());
        for (index, entry) in entries.enumerate() {
            for (offset, byte) in entry.to_le_bytes().iter().enumerate() {
                to.add(36 + 8 * index + offset).write_volatile(*byte);
            }
        }
        set_checksum(to, 9, length);
        for (offset, byte) in first.to_le_bytes().iter().enumerate() {
            pointer.add(24 + offset).write_volatile(*byte);
        }
        let mut stated = [0u8; 4];
        for (offset, byte) in stated.iter_mut().enumerate() {
            *byte = pointer.add(20 + offset).read_volatile();
        }
        set_checksum(pointer, 32, u32::from_le_bytes(stated) as usize);
    }
}

/// Sets the checksum byte at `at` in the `length` bytes from `table` so
/// that they sum to zero (ACPI 6.5, sections 5.2.5.3 and 5.2.6).
///
/// # Safety
///
/// The `length` bytes from `table` must be valid to read and write, `at`
/// among them, with no slice of them alive.
#[cfg(feature = "unreadable-tables")]
unsafe fn set_checksum(table: *mut u8, at: usize, length: usize) {
    // SAFETY: by this function's contract.
    unsafe {
        table.add(at).write_volatile(0);
        let sum = (0..length).fold(0u8, |sum, offset| {
            sum.wrapping_add(table.add(offset).read_volatile())
        });
        table.add(at).write_volatile(sum.wrapping_neg());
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
