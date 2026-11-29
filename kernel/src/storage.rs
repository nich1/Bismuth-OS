//! The kernel's first step towards its disk: the first NVMe controller the
//! walk of the PCI buses kept is found, its first address register sized,
//! its register block mapped as device memory, memory decoding turned on,
//! and its capabilities, version, configuration and status read and
//! printed (`docs/kernel.md`, "Reaching a device"). What is decided and
//! printed is in `nvme` and `found`, which have no hardware code; this file
//! takes the steps. Every failure is a line, and the kernel carries on.

use crate::found::{self, Kept};
use crate::nvme::{self, NvmeError, Reached};
use crate::physical::Physical;
use crate::space::{DeviceArea, DeviceError};
use crate::{Memory, device, ecam, pci, serial};

/// Prints `BISMUTH KERNEL NVME ...` for the first NVMe controller in
/// `kept`, [`nvme::NONE`] if there is none, or its error line.
pub fn read_controller(
    memory: &mut Memory,
    root: u64,
    area: &mut DeviceArea,
    physical: &Physical,
    kept: &Kept<device::Registers>,
    serial: &serial::Com1,
) {
    let Some(controller) = nvme::find(kept) else {
        serial.write_str(nvme::NONE);
        serial.write_str("\n");
        return;
    };
    let line = match reach(memory, root, area, physical, kept, &controller) {
        Ok(reached) => nvme::line(&reached),
        Err(error) => nvme::error_line(controller.at, &error),
    };
    crate::print_line(serial, &line);
}

/// The steps, in order; the first failure ends them.
fn reach(
    memory: &mut Memory,
    root: u64,
    area: &mut DeviceArea,
    physical: &Physical,
    kept: &Kept<device::Registers>,
    controller: &found::Found,
) -> Result<Reached, NvmeError> {
    // SAFETY: the function is one the walk found, of the NVMe class, and
    // nothing else in the kernel drives it: this is the one call of
    // `ecam::config` in the kernel, its bus's mapping is kept only in
    // `kept`, the walk's record, lent once to `kernel_main`, and the
    // kernel's one device area refuses a second mapping of the bus or of
    // the register block mapped below. The writes made through it are
    // the sizing of its first address register, with decoding off while
    // the register holds all ones, the register put back and decoding
    // turned back on only once it reads as found (`found::size_bar`), and
    // the memory decoding bit set in its command register if it is off
    // (`found::enable_memory`), which makes its register block answer at
    // the address the firmware gave it. Neither changes bus mastering. It
    // is as the firmware left it: under QEMU on, with the controller
    // enabled and the admin queues of the firmware's own driver set up in
    // memory the firmware owned. So the controller can start accesses of
    // its own, but the kernel gives it no command, no doorbell write and
    // no memory of its own to reach, and these writes and the reads after
    // them ask it for none. Not established: that the controller starts
    // none unasked, and that the firmware's queues lie in memory the kernel
    // never gives out (the tracker is never given boot-services memory,
    // "Free memory" in `docs/kernel.md`, but where the queues lie is not
    // read; under QEMU both were seen in boot-services memory). The
    // driver's next step, resetting the controller, settles both. Until
    // it does, boot-services memory must not be given out.
    let mut config = unsafe { ecam::config(kept, controller.at) }.ok_or(NvmeError::NoBus)?;
    let sized = found::size_bar(&mut config, 0).map_err(NvmeError::Sizing)?;
    let block = nvme::block(&sized)?;
    let (registers, taken) =
        ecam::map_device(memory, root, area, physical, block.base, block.length)
            .map_err(NvmeError::Map)?;
    let planned = *registers.planned();
    let expected = pci::table_frames(planned.virtual_start, planned.length);
    if taken != expected {
        return Err(NvmeError::Frames {
            planned: expected,
            taken,
        });
    }
    ecam::check_pages(physical, root, &planned).map_err(NvmeError::Map)?;
    found::enable_memory(&mut config).map_err(NvmeError::Decoding)?;
    let values = nvme::read_registers(&mut Controller(&registers)).map_err(NvmeError::Read)?;
    Ok(Reached {
        at: controller.at,
        bar: sized.bar,
        size: block.length,
        values,
        frames: taken,
        in_use: memory.tracker.counts().in_use,
    })
}

/// The controller's register block, mapped; read only by
/// `nvme::read_registers`, at its fixed offsets.
struct Controller<'a>(&'a device::Registers);

impl nvme::Controller for Controller<'_> {
    fn read(&mut self, offset: u64) -> Result<u32, DeviceError> {
        // SAFETY: the registers are the controller's block, mapped whole
        // from its sized first address register, with memory decoding on.
        // Only `nvme::read_registers` reads through this, and only CAP
        // (two 32-bit halves), VS, CC and CSTS, as aligned 32-bit reads,
        // which NVM Express 1.4, section 3, "Controller Registers", allows
        // for every register. Their fields are read-only, read and
        // written by software, or, in CSTS, cleared by writing ones; none
        // is cleared by reading (the same section's register definitions,
        // checked against its text). The specification was not found to
        // say in so many words that reading them has no other effect.
        // `read_u32` refuses an offset outside the block or
        // unaligned. Nothing else drives the controller: the firmware's
        // boot services have ended.
        unsafe { self.0.read_u32(offset) }
    }
}
