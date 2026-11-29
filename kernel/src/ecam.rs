//! The kernel's reads of PCI configuration space: the MCFG found through
//! the ACPI tables, each walked bus mapped whole into the device area with
//! `device::map`, and each function's header read through the mapping with
//! `Registers::read_u32`. What is walked, what is checked and what is
//! printed is decided in `pci`, which has no hardware code; this file only
//! gives it the mappings and the reads (`docs/kernel.md`, "The PCI buses").

use crate::pci::{self, Mapped, PciError};
use crate::physical::{self, Physical};
use crate::space::{self, DeviceArea, DeviceError};
use crate::{Memory, device, serial};

/// Reads the MCFG the ACPI reading kept (`found`: its address and bytes),
/// prints a line per entry, walks the buses, printing a line per function
/// found, and prints `BISMUTH KERNEL PCI WALK ...` with the frames the
/// tracker has in use after it. No MCFG prints [`pci::NO_MCFG`], and one
/// the reader refuses [`pci::no_mcfg_line`]: the kernel does without the
/// buses, and prints the walk's line with nothing walked. On a failure of
/// the walk prints its error line and stops.
pub fn walk_buses(
    memory: &mut Memory,
    root: u64,
    area: &mut DeviceArea,
    found: Option<(u64, &[u8])>,
    physical: &Physical,
    serial: &serial::Com1,
) {
    // How deep the walk takes the stack, for the line.
    crate::cpu::mark_stack();
    let fail = |error: PciError| -> ! {
        crate::print_line(serial, &pci::error_line(&error));
        crate::stop_failed()
    };
    let mcfg = found.map(|(at, bytes)| (at, bismuth_pci::Mcfg::read(bytes)));
    let walked = match mcfg {
        None => {
            serial.write_str(pci::NO_MCFG);
            serial.write_str("\n");
            pci::Walked::default()
        }
        Some((at, Err(error))) => {
            crate::print_line(serial, &pci::no_mcfg_line(at, error));
            pci::Walked::default()
        }
        Some((_, Ok(mcfg))) => {
            for entry in mcfg.allocations() {
                crate::print_line(serial, &pci::entry_line(&entry));
            }
            let mut space = Ecam {
                memory: &mut *memory,
                root,
                area,
                physical,
                bus: None,
            };
            pci::walk(&mcfg, &mut space, |event| {
                crate::print_line(serial, &pci::event_line(&event));
            })
            .unwrap_or_else(|error| fail(error))
        }
    };
    let stack = crate::cpu::stack_used();
    let in_use = memory.tracker.counts().in_use;
    crate::print_line(serial, &pci::walked_line(&walked, in_use, stack));
}

/// Configuration space through device mappings: one bus mapped at a time,
/// the last one read.
struct Ecam<'a> {
    memory: &'a mut Memory,
    root: u64,
    area: &'a mut DeviceArea,
    physical: &'a Physical,
    bus: Option<device::Registers>,
}

impl pci::Space for Ecam<'_> {
    fn check(&self, start: u64, length: u64) -> Result<(), DeviceError> {
        let regions = self.memory.regions.regions();
        space::plan(self.area, regions, self.physical.reach(), start, length).map(|_| ())
    }

    fn map_bus(&mut self, start: u64) -> Result<Mapped, DeviceError> {
        // Two steps of their own, never inlined, so that the table builder's
        // reader and the lookup's, 4 KiB of buffer each, are never on the
        // stack together.
        let (registers, frames) = self.map_whole(start)?;
        let planned = *registers.planned();
        self.check_pages(&planned)?;
        self.bus = Some(registers);
        Ok(Mapped {
            virtual_start: planned.virtual_start,
            frames,
        })
    }

    fn read(&mut self, offset: u64) -> Result<u32, DeviceError> {
        let registers = self.bus.as_ref().ok_or(DeviceError::Register(offset))?;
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

impl Ecam<'_> {
    /// Maps the bus from physical address `start` with `device::map`, and
    /// gives its registers and the table frames the mapping took.
    #[inline(never)]
    fn map_whole(&mut self, start: u64) -> Result<(device::Registers, u64), DeviceError> {
        let block = crate::block(self.memory);
        let reach = self.physical.reach();
        // SAFETY: the regions are the kernel's copy and the map was proved;
        // `block` is the tracker's. Used only by `device::map` to map into
        // `root`, the kernel's own top-level table, under the device area's
        // entry.
        let mut tables = unsafe {
            physical::OwnTables::new(
                self.physical,
                &mut self.memory.tracker,
                self.memory.regions.regions(),
                block,
            )
        };
        let registers = device::map(
            &mut tables,
            self.root,
            self.area,
            self.memory.regions.regions(),
            reach,
            start,
            pci::BUS_BYTES,
        )?;
        Ok((registers, tables.taken))
    }

    /// Looks every page of the mapping `planned` describes up again from
    /// the kernel's table, as for the local interrupt controller: each must
    /// lead to its own physical page, readable, writable, not executable,
    /// uncached.
    #[inline(never)]
    fn check_pages(&self, planned: &space::Planned) -> Result<(), DeviceError> {
        // SAFETY: only for `translate_caching` from `root`, the top-level
        // table in CR3, whose tables are the kernel's and the boot stage's,
        // in memory the map covers.
        let mut reader = unsafe { physical::Tables::new(self.physical) };
        for offset in (0..planned.length).step_by(bismuth_handoff::PAGE_SIZE as usize) {
            let at = planned.virtual_start + offset;
            let found = bismuth_paging::translate_caching(&mut reader, self.root, at);
            if reader.outside.is_some() {
                return Err(DeviceError::NotAsMapped(at));
            }
            space::check_mapped(planned, offset, found)?;
        }
        Ok(())
    }
}
