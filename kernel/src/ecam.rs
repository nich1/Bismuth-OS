//! The kernel's reads of PCI configuration space: the MCFG found through
//! the ACPI tables, each walked bus mapped whole into the device area with
//! `device::map`, and each function's header read through the mapping with
//! `Registers::read_u32`. What is walked, what is checked and what is
//! printed is decided in `pci`, which has no hardware code; this file only
//! gives it the mappings and the reads (`docs/kernel.md`, "The PCI buses").
//! Each bus's mapping and each function found are kept in a
//! `found::Kept`, through which a driver reads and writes a function's
//! configuration space again ([`config`]; `docs/kernel.md`, "Reaching a
//! device").

use crate::acpi::Optional;
use crate::found::{self, Kept};
use crate::lend::LendOnce;
use crate::pci::{self, Event, Location, Mapped, PciError};
use crate::physical::{self, Physical};
use crate::space::{self, DeviceArea, DeviceError};
use crate::{Memory, device, serial};

/// What the walk keeps for the drivers, in static memory rather than in
/// `kernel_main`'s frame: about 3.1 KiB, whose empty slots are all zero
/// bytes, so it costs no bytes of the kernel's file.
static KEPT: LendOnce<Kept<device::Registers>> = LendOnce::new(Kept::new());

/// The record the walk keeps, the first time it is asked for; `None` every
/// time after.
pub fn kept() -> Option<&'static mut Kept<device::Registers>> {
    KEPT.take()
}

/// Takes the MCFG the ACPI reading kept (`found`, already accepted by its
/// reader), prints a line per entry, walks the buses, printing a line per
/// function found, and prints `BISMUTH KERNEL PCI WALK ...` with the frames
/// the tracker has in use after it, keeping in `kept` the functions found
/// and followed and every bus's mapping, up to its bounds (past them,
/// `BISMUTH KERNEL PCI NOT KEPT ...` follows). No MCFG listed prints
/// [`pci::NO_MCFG`], and every one listed refused [`pci::no_mcfg_line`]
/// with the last one's reason: the kernel does without the buses, keeps
/// nothing in `kept`, and prints the walk's line with nothing walked. On a
/// failure of the walk prints its error line and stops.
pub fn walk_buses(
    memory: &mut Memory,
    root: u64,
    area: &mut DeviceArea,
    found: &Optional<bismuth_pci::Mcfg>,
    physical: &Physical,
    kept: &mut Kept<device::Registers>,
    serial: &serial::Com1,
) {
    // How deep the walk takes the stack, for the line.
    crate::cpu::mark_stack();
    let fail = |error: PciError| -> ! {
        crate::print_line(serial, &pci::error_line(&error));
        crate::stop_failed()
    };
    let walked = match found {
        Optional::Unlisted => {
            serial.write_str(pci::NO_MCFG);
            serial.write_str("\n");
            pci::Walked::default()
        }
        Optional::Refused(error) => {
            crate::print_line(serial, &pci::no_mcfg_line(error));
            pci::Walked::default()
        }
        Optional::Accepted(mcfg) => {
            for entry in mcfg.allocations() {
                crate::print_line(serial, &pci::entry_line(&entry));
            }
            let Kept { functions, buses } = &mut *kept;
            let mut space = Ecam {
                memory: &mut *memory,
                root,
                area,
                physical,
                buses,
            };
            pci::walk(mcfg, &mut space, |event| {
                crate::print_line(serial, &pci::event_line(&event));
                if let Event::Function(function) = event {
                    functions.add(function);
                }
            })
            .unwrap_or_else(|error| fail(error))
        }
    };
    let stack = crate::cpu::stack_used();
    let in_use = memory.tracker.counts().in_use;
    crate::print_line(serial, &pci::walked_line(&walked, in_use, stack));
    if let Some(line) = found::not_kept_line(kept) {
        crate::print_line(serial, &line);
    }
}

/// Configuration space through device mappings: one bus mapped at a time,
/// the last one read, every one kept.
struct Ecam<'a> {
    memory: &'a mut Memory,
    root: u64,
    area: &'a mut DeviceArea,
    physical: &'a Physical,
    buses: &'a mut found::Buses<device::Registers>,
}

impl pci::Space for Ecam<'_> {
    fn check(&self, start: u64, length: u64) -> Result<(), DeviceError> {
        let regions = self.memory.regions.regions();
        space::plan(self.area, regions, self.physical.reach(), start, length).map(|_| ())
    }

    fn map_bus(&mut self, segment: u16, bus: u8, start: u64) -> Result<Mapped, DeviceError> {
        // Two steps of their own, never inlined, so that the table builder's
        // reader and the lookup's, 4 KiB of buffer each, are never on the
        // stack together.
        let (registers, frames) = map_device(
            self.memory,
            self.root,
            self.area,
            self.physical,
            start,
            pci::BUS_BYTES,
        )?;
        let planned = *registers.planned();
        check_pages(
            self.physical,
            self.memory.regions.regions(),
            self.root,
            &planned,
        )?;
        self.buses.add(segment, bus, registers);
        Ok(Mapped {
            virtual_start: planned.virtual_start(),
            frames,
        })
    }

    fn read(&mut self, offset: u64) -> Result<u32, DeviceError> {
        let registers = self.buses.last().ok_or(DeviceError::Register(offset))?;
        // SAFETY: the registers are one bus of configuration space, mapped
        // whole, and `pci` reads only the 64-byte header of a function, a
        // dword at a time at a multiple of 4 (PCI Express Base
        // Specification, ECAM: a dword read of configuration space is one
        // configuration read). Reading the header changes nothing on the
        // device: its status bits are cleared by writing them, not by
        // reading (PCI Local Bus Specification, "Device Status"). A read of
        // an absent function returns all ones; on PCI Express it may also
        // set error status bits for the unsupported request, which nothing
        // reads yet. Nothing else in the kernel drives these devices.
        unsafe { registers.read_u32(offset) }
    }
}

/// Maps the `length` bytes of device memory from physical address `start`
/// with `device::map` under `root`, the kernel's own top-level table, and
/// gives its registers and the table frames the mapping took.
#[inline(never)]
pub fn map_device(
    memory: &mut Memory,
    root: u64,
    area: &mut DeviceArea,
    physical: &Physical,
    start: u64,
    length: u64,
) -> Result<(device::Registers, u64), DeviceError> {
    let reach = physical.reach();
    // SAFETY: the regions are the kernel's copy and the map was proved.
    let mut tables = unsafe {
        physical::OwnTables::new(
            physical,
            &mut memory.tracker,
            memory.tables,
            memory.regions.regions(),
        )
    };
    let registers = device::map(
        &mut tables,
        root,
        area,
        memory.regions.regions(),
        reach,
        start,
        length,
    )?;
    Ok((registers, tables.taken))
}

/// Looks every page of the mapping `planned` describes up again from
/// `root`, the kernel's table in CR3, as for the local interrupt
/// controller: each must lead to its own physical page, readable,
/// writable, not executable, uncached.
#[inline(never)]
pub fn check_pages(
    physical: &Physical,
    regions: impl Iterator<Item = bismuth_handoff::Region> + Clone,
    root: u64,
    planned: &space::Planned,
) -> Result<(), DeviceError> {
    // SAFETY: only for `translate_caching` from `root`, the top-level
    // table in CR3, whose tables are the kernel's and the boot stage's,
    // in memory the map covers; callers pass the kernel's copied regions.
    let mut reader = unsafe { physical::Tables::new(physical, regions) };
    for offset in (0..planned.length()).step_by(bismuth_handoff::PAGE_SIZE as usize) {
        let at = planned.virtual_start() + offset;
        let found = bismuth_paging::translate_caching(&mut reader, root, at);
        if reader.outside.is_some() {
            return Err(DeviceError::NotAsMapped(at));
        }
        space::check_mapped(planned, offset, found)?;
    }
    Ok(())
}

/// One function's configuration space, read and written through the
/// mapping of its bus the walk kept: each register refused unless it lies
/// inside the function's 4 KiB (`found::offset_in_bus`), then by the
/// mapping's own checks, inside the bus and aligned at its own address
/// (`space::register_at`), the same for a write as for a read.
pub struct Config<'a> {
    bus: &'a device::Registers,
    at: Location,
}

/// The configuration space of the function at `at`, if the walk kept its
/// bus's mapping.
///
/// # Safety
///
/// The function must be one the walk found there, nothing else may drive
/// it while the result lives, and every value the caller writes through it
/// must have no effect on the device, or on the system through it, that
/// the caller has not accounted for: a write to configuration space can
/// move what the device decodes, turn its decoding off or let it start
/// accesses of its own (PCI Local Bus Specification 3.0, "Configuration
/// Space Organization", "Device Control", "Base Addresses").
pub unsafe fn config<'a>(kept: &'a Kept<device::Registers>, at: Location) -> Option<Config<'a>> {
    kept.bus(at).map(|bus| Config { bus, at })
}

impl found::Config for Config<'_> {
    fn read(&mut self, offset: u64) -> Result<u32, DeviceError> {
        let offset = found::offset_in_bus(self.at, offset)?;
        // SAFETY: the bus is one mapped whole by the walk, and that mapping
        // is its only one: the kernel's one device area refused any other
        // over its pages. Nothing else drives this function through it:
        // `config` is the one way to a `Config`, and its one caller is
        // `storage::reach` (the record holding the mapping being lent
        // once does not show that by itself, since `config` only borrows
        // it). The offset lies
        // inside the function's own 4 KiB, and `read_u32` refuses one not
        // aligned or outside the bus. A dword read of configuration space
        // is one configuration read (PCI Express Base Specification, ECAM),
        // which changes nothing on the device: status bits are cleared by
        // writing them ("Device Status"). By `config`'s contract nothing
        // else drives the function.
        unsafe { self.bus.read_u32(offset) }
    }

    fn write(&mut self, offset: u64, value: u32) -> Result<(), DeviceError> {
        let offset = found::offset_in_bus(self.at, offset)?;
        // SAFETY: the same checks as the read; that the value's effect is
        // accounted for is `config`'s contract, which its caller took on.
        unsafe { self.bus.write_u32(offset, value) }
    }
}
