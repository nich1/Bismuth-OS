//! The kernel's first steps towards its disk: the first NVMe controller the
//! walk of the PCI buses kept is found, its first address register sized,
//! its register block mapped as device memory, memory decoding turned on,
//! and its capabilities, version, configuration and status read and
//! printed; then it is taken from the firmware: reset, timed by the
//! reference clock, and its bus mastering turned off, and that printed
//! (`docs/kernel.md`, "Reaching a device"). What is decided and printed is
//! in `nvme` and `found`, which have no hardware code; this file takes the
//! steps. Every failure is a line, and the kernel carries on.

use crate::controllers::Timekeeper;
use crate::found::{self, Kept};
use crate::nvme::{self, NvmeError, Reached, Taken};
use crate::physical::Physical;
use crate::space::{DeviceArea, DeviceError};
use crate::timing::Counter;
use crate::{Memory, cpu, device, ecam, pci, serial};

/// Prints `BISMUTH KERNEL NVME ...` for the first NVMe controller in
/// `kept`, [`nvme::NONE`] if there is none, or its error line; once its
/// registers are read, resets it, timed by `clock`, turns its bus
/// mastering off and prints `BISMUTH KERNEL NVME RESET ...` or its error
/// line.
pub fn read_controller(
    memory: &mut Memory,
    root: u64,
    area: &mut DeviceArea,
    physical: &Physical,
    kept: &Kept<device::Registers>,
    clock: &Timekeeper,
    serial: &serial::Com1,
) {
    let Some(controller) = nvme::find(kept) else {
        serial.write_str(nvme::NONE);
        serial.write_str("\n");
        return;
    };
    match reach(memory, root, area, physical, kept, &controller) {
        Ok((reached, registers, mut config)) => {
            crate::print_line(serial, &nvme::line(&reached));
            let taken = take(&registers, &mut config, &reached, clock);
            crate::print_line(serial, &nvme::reset_line(&taken));
        }
        Err(error) => crate::print_line(serial, &nvme::error_line(controller.at, &error)),
    }
}

/// The steps, in order; the first failure ends them. Gives what was
/// reached, the register block's mapping and the function's configuration
/// space.
fn reach<'a>(
    memory: &mut Memory,
    root: u64,
    area: &mut DeviceArea,
    physical: &Physical,
    kept: &'a Kept<device::Registers>,
    controller: &found::Found,
) -> Result<(Reached, device::Registers, ecam::Config<'a>), NvmeError> {
    // SAFETY: the function is one the walk found, of the NVMe class, and
    // nothing else in the kernel drives it: this is the one call of
    // `ecam::config` in the kernel, its bus's mapping is kept only in
    // `kept`, the walk's record, lent once to `kernel_main`, and the
    // kernel's one device area refuses a second mapping of the bus or of
    // the register block mapped below. The writes made through it are
    // the sizing of its first address register, with decoding off while
    // the register holds all ones, the register put back and decoding
    // turned back on only once it reads as found (`found::size_bar`); the
    // memory decoding bit set in its command register if it is off
    // (`found::enable_memory`), which makes its register block answer at
    // the address the firmware gave it; and, once `take` has reset the
    // controller (or failed to), the bus master bit cleared, every other
    // bit as read and the status half written as zero, which clears none
    // of its bits (`found::stop_bus_mastering`): from then on the function
    // may issue no memory or I/O request of its own (NVM Express 1.4,
    // 2.1.2, "CMD", BME), which takes nothing from the kernel, since
    // nothing of the kernel's asks it for one. Until then bus mastering is
    // as the firmware left it: under QEMU on, with the controller enabled
    // and the admin queues of the firmware's own driver set up in memory
    // the firmware owned, so it can start accesses of its own at whatever
    // those queues point to; the kernel gives it no command, no doorbell
    // write and no memory of its own to reach, and gives out no
    // boot-services memory (the tracker is never given any, "Free memory"
    // in `docs/kernel.md`). Once bus mastering is off, turned off or found
    // off, it can reach no memory, whatever the reset gave (2.1.2, BME), so
    // boot-services memory may then be given out as far as this controller
    // goes. Only that far: the other devices the firmware drove are not
    // looked at (under QEMU the USB controller is left with bus mastering
    // on, though halted), and giving that memory out waits on them too.
    // Where bus mastering could not be turned off, or a step before the
    // reset failed so that neither was tried, its line says so and the
    // rule stands.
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
    let reached = Reached {
        at: controller.at,
        bar: sized.bar,
        size: block.length,
        values,
        frames: taken,
        in_use: memory.tracker.counts().in_use,
    };
    Ok((reached, registers, config))
}

/// Takes the controller from the firmware (`nvme::take`, which decides the
/// order: the reset through `registers`, timed by `clock`, then bus
/// mastering turned off through `config` whatever the reset gave). Its
/// state stays in this frame, not `kernel_main`'s.
fn take(
    registers: &device::Registers,
    config: &mut ecam::Config<'_>,
    reached: &Reached,
    clock: &Timekeeper,
) -> Taken {
    nvme::take(&mut Controller(registers), config, reached, &Clock(clock))
}

/// The controller's register block, mapped; read only by
/// `nvme::read_registers` and `nvme::reset`, and written only by
/// `nvme::reset`, at their fixed offsets.
struct Controller<'a>(&'a device::Registers);

impl nvme::Controller for Controller<'_> {
    fn read(&mut self, offset: u64) -> Result<u32, DeviceError> {
        // SAFETY: the registers are the controller's block, mapped whole
        // from its sized first address register, with memory decoding on.
        // Only `nvme::read_registers` and `nvme::reset` read through this,
        // and only CAP (two 32-bit halves), VS, CC and CSTS, as aligned
        // 32-bit reads, which NVM Express 1.4, section 3, "Controller
        // Registers", allows for every register. Their fields are
        // read-only, read and written by software, or, in CSTS, cleared by
        // writing ones; none is cleared by reading (the same section's
        // register definitions, checked against its text). The
        // specification was not found to say in so many words that reading
        // them has no other effect. `read_u32` refuses an offset outside
        // the block or unaligned. Nothing else drives the controller: the
        // firmware's boot services have ended.
        unsafe { self.0.read_u32(offset) }
    }

    fn write(&mut self, offset: u64, value: u32) -> Result<(), DeviceError> {
        // SAFETY: the registers are the controller's block, mapped as for
        // `read`. Only `nvme::reset` writes through this, and only CC
        // (offset 14h, 32 bits, NVM Express 1.4, 3.1.5), once, with the
        // value `Configuration::disabling` gives of the CC it read just
        // before: EN cleared, which resets the controller (3.1.5, EN;
        // 7.3.2): it stops processing commands, deletes its I/O queues,
        // resets its admin queues and posts no completion while EN is 0;
        // SHN cleared to "no notification; no effect"; every other bit as
        // read, so none of AMS, MPS, CSS, IOSQES and IOCQES is changed
        // while EN is 1 (3.1.5). It writes it only when EN read 1 and RDY
        // read 1, clearing EN while RDY is 0 having undefined results
        // (3.1.5, EN). The kernel has no command, queue or data of the
        // controller's outstanding, so the reset loses none of its work;
        // what the firmware's driver left there is the firmware's, its
        // boot services ended. `write_u32` refuses an offset outside the
        // block or unaligned. Nothing else drives the controller.
        unsafe { self.0.write_u32(offset, value) }
    }
}

/// The reference clock, for the reset's waits.
struct Clock<'a>(&'a Timekeeper);

impl nvme::Clock for Clock<'_> {
    fn rate(&self) -> bismuth_timers::Rate {
        self.0.rate
    }

    fn counter(&self) -> Counter {
        self.0.counter
    }

    fn read(&self) -> u64 {
        self.0.read()
    }

    fn pause(&self) {
        cpu::spin_hint();
    }
}
