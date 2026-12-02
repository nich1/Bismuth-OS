//! The kernel's first steps towards its disk: the first NVMe controller the
//! walk of the PCI buses kept is found, its first address register sized,
//! its register block mapped as device memory, memory decoding turned on,
//! and its capabilities, version, configuration and status read and
//! printed; then it is taken from the firmware: reset, timed by the
//! reference clock, and its bus mastering turned off, and that printed;
//! then it is brought up under the kernel's ownership: three frames lent to
//! it for its admin queues and one buffer, the queue registers written,
//! bus mastering back on, the controller enabled and asked who it is, and
//! that printed (`docs/kernel.md`, "Reaching a device"). What is decided
//! and printed is in `nvme` and `found`, which have no hardware code, and
//! the queues' bookkeeping in the `bismuth-nvme` library; this file takes
//! the steps and keeps what the driver keeps. Every failure is a line, and
//! the kernel carries on.

use bismuth_nvme::queue::Pair;

use crate::controllers::Timekeeper;
use crate::dma::{DeviceFrame, Refused};
use crate::found::{self, Kept};
use crate::lend::LendOnce;
use crate::nvme::{self, AdminMemory, Left, NoFrames, NvmeError, Reached, Taken};
use crate::pci::Location;
use crate::physical::Physical;
use crate::space::{DeviceArea, DeviceError};
use crate::timing::Counter;
use crate::{Memory, cpu, device, ecam, pci, serial};

/// What the NVMe driver keeps for as long as the kernel runs: once the
/// controller has been given its frames, the controller's mapping, the
/// admin queues' bookkeeping and the three frames, whether the bring-up
/// succeeded or not, so that a frame the controller was given is never
/// freed (`docs/kernel.md`, "Reaching a device", "Memory the controller
/// writes").
pub struct Driver {
    pub admin: Option<Admin>,
}

/// The controller brought up, or tried: what the next step builds on.
// Kept, not read yet: the next step (the I/O queues and a read) reads it.
#[allow(dead_code)]
pub struct Admin {
    pub at: Location,
    pub registers: device::Registers,
    pub pair: Pair,
    pub frames: AdminFrames,
    /// Whether it was left enabled with these queues (`nvme::Left::Enabled`).
    pub enabled: bool,
}

/// The driver's record, in static memory rather than in `kernel_main`'s
/// frame. Empty until the controller is given its frames.
static DRIVER: LendOnce<Driver> = LendOnce::new(Driver { admin: None });

/// The NVMe driver's record, the first time it is asked for; `None` every
/// time after.
pub fn driver() -> Option<&'static mut Driver> {
    DRIVER.take()
}

/// Prints `BISMUTH KERNEL NVME ...` for the first NVMe controller in
/// `kept`, [`nvme::NONE`] if there is none, or its error line; once its
/// registers are read, resets it, timed by `clock`, turns its bus
/// mastering off and prints `BISMUTH KERNEL NVME RESET ...` or its error
/// line; then, if that left it disabled with bus mastering off, brings it
/// up and prints `BISMUTH KERNEL NVME ENABLE ...` and `BISMUTH KERNEL NVME
/// IDENTIFY ...`, or their error lines, keeping what it gave the
/// controller in `driver`.
#[allow(clippy::too_many_arguments)]
pub fn read_controller(
    memory: &mut Memory,
    root: u64,
    area: &mut DeviceArea,
    physical: &Physical,
    kept: &Kept<device::Registers>,
    clock: &Timekeeper,
    driver: &mut Driver,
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
            if taken.reset.is_ok() && taken.master.is_ok() {
                bring_up(
                    memory,
                    physical,
                    &reached,
                    registers,
                    &mut config,
                    clock,
                    driver,
                    serial,
                );
            } else {
                crate::print_line(serial, &nvme::not_tried_line(reached.at));
            }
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
    // the address the firmware gave it; once `take` has reset the
    // controller (or failed to), the bus master bit cleared, every other
    // bit as read and the status half written as zero, which clears none
    // of its bits (`found::stop_bus_mastering`): from then on the function
    // may issue no memory or I/O request of its own (NVM Express 1.4,
    // 2.1.2, "CMD", BME). Until then bus mastering is as the firmware left
    // it: under QEMU on, with the controller enabled and the admin queues
    // of the firmware's own driver set up in memory the firmware owned, so
    // it can start accesses of its own at whatever those queues point to;
    // the kernel gives it no command, no doorbell write and no memory of
    // its own to reach, and gives out no boot-services memory (the tracker
    // is never given any, "Free memory" in `docs/kernel.md`). Then, only
    // if the reset left it disabled and bus mastering off, `bring_up`
    // refuses a controller with boot partitions (CAP.BPS), a controller
    // memory buffer (CAP.CMBS) or a persistent memory region (CAP.PMRS)
    // before reading or writing anything, reads its capability list (MSI
    // and MSI-X must be off) and, once AQA, ASQ and ACQ read back the
    // kernel's own queues, sets the bus master bit again with Interrupt
    // Disable (bit 10), every other bit as read and the status half zero
    // (`found::start_bus_mastering`). From then on it may reach memory.
    // Of the registers in which the host gives the controller a host
    // memory address (NVM Express 1.4, section 3.1), ASQ and ACQ hold
    // frames the tracker handed the kernel and the driver keeps for good,
    // just read back; BPMBL, the boot partition buffer (3.1.15), is used
    // only by a controller with boot partitions, which is not brought up,
    // since a reset that wrote nothing (EN found 0) would leave whatever
    // the firmware put there; no I/O queue exists and no command is
    // outstanding when it is turned on, so no PRP names anything; and MSI
    // and MSI-X, off, use no address. And those addresses mean host
    // memory: a controller memory buffer or persistent memory region whose
    // memory space is enabled makes host-supplied addresses inside its
    // range reference the controller's own memory instead (3.1.16,
    // 3.1.23), and its control register (CMBMSC, PMRMSC) is not reset by a
    // Controller Reset (7.3.2), so a controller with either is not brought
    // up. So none is the firmware's, and each is host memory, when bus
    // mastering comes on. With Interrupt Disable it asserts no pin
    // interrupt. On a failure after that, the bit is cleared again
    // (`found::stop_bus_mastering`), after a second reset if the
    // controller was enabled. So boot-services memory may be given out as
    // far as this controller goes once its reset line shows bus mastering
    // off, and after it whatever the bring-up gave: the controller then
    // holds no address of the firmware's, bus mastering on or off. Only
    // that far: the other devices the firmware drove are not looked at
    // (under QEMU the USB controller is left with bus mastering on, though
    // halted), and giving that memory out waits on them too. Where bus
    // mastering could not be turned off at the reset, or a step before the
    // reset failed so that neither was tried, its line says so and the
    // rule stands: no boot-services memory may be given out.
    let mut config = unsafe { ecam::config(kept, controller.at) }.ok_or(NvmeError::NoBus)?;
    let sized = found::size_bar(&mut config, 0).map_err(NvmeError::Sizing)?;
    let block = nvme::block(&sized)?;
    let (registers, taken) =
        ecam::map_device(memory, root, area, physical, block.base, block.length)
            .map_err(NvmeError::Map)?;
    let planned = *registers.planned();
    let expected = pci::table_frames(planned.virtual_start(), planned.length());
    if taken != expected {
        return Err(NvmeError::Frames {
            planned: expected,
            taken,
        });
    }
    ecam::check_pages(physical, memory.regions.regions(), root, &planned)
        .map_err(NvmeError::Map)?;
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

/// Three frames from the tracker, lent for the admin submission queue, the
/// admin completion queue and the buffer, in that order; each zeroed. On a
/// failure the frames not lent yet are given back (no device has their
/// addresses); a frame already lent stays in use.
fn admin_frames(memory: &mut Memory, physical: &Physical) -> Result<AdminFrames, NoFrames> {
    let first = memory.tracker.allocate().ok_or(NoFrames::Free)?;
    let Some(second) = memory.tracker.allocate() else {
        let _ = memory.tracker.free(first);
        return Err(NoFrames::Free);
    };
    let Some(third) = memory.tracker.allocate() else {
        let _ = memory.tracker.free(first);
        let _ = memory.tracker.free(second);
        return Err(NoFrames::Free);
    };
    let mut lent = [None, None, None];
    let mut waiting = [Some(first), Some(second), Some(third)];
    for (slot, frame) in lent.iter_mut().zip(waiting.iter_mut()) {
        let Some(frame) = frame.take() else {
            continue;
        };
        // SAFETY: the regions are the kernel's copy of the hand-off's, and
        // the map was proved before the tracker was built (`kernel_main`).
        // The frame is one the tracker just handed out, its token here.
        match unsafe { DeviceFrame::lend(physical, memory.regions.regions(), frame) } {
            Ok(device) => *slot = Some(device),
            Err((frame, refusal)) => {
                let error = match refusal {
                    Refused::Lend(_) => NoFrames::Refused(frame.address()),
                    Refused::NotZero(at) => NoFrames::NotZero(at),
                };
                let _ = memory.tracker.free(frame);
                for frame in waiting.iter_mut().filter_map(Option::take) {
                    let _ = memory.tracker.free(frame);
                }
                return Err(error);
            }
        }
    }
    match lent {
        [Some(submission), Some(completion), Some(data)] => Ok(AdminFrames {
            submission,
            completion,
            data,
        }),
        // Every slot was filled above or the function returned.
        _ => Err(NoFrames::Free),
    }
}

/// Brings the controller up (`nvme::bring_up`) with three frames of its
/// own and prints its lines; keeps the frames, the mapping and the
/// queues' state in `driver` for good, whatever came of it.
#[allow(clippy::too_many_arguments)]
fn bring_up(
    memory: &mut Memory,
    physical: &Physical,
    reached: &Reached,
    registers: device::Registers,
    config: &mut ecam::Config<'_>,
    clock: &Timekeeper,
    driver: &mut Driver,
    serial: &serial::Com1,
) {
    // The queues' bookkeeping first, so that its refusal (the constants
    // are inside 2 to 65,536, so it never comes) takes no frame.
    let Ok(mut pair) = Pair::new(0, nvme::SUBMISSION_ENTRIES, nvme::COMPLETION_ENTRIES) else {
        crate::print_line(
            serial,
            &nvme::frames_error_line(reached.at, NoFrames::Sizes),
        );
        return;
    };
    // With `nvme-stale-frames`, for the boot test, the frames taken next
    // first hold what a stale completion queue would, so that a lend that
    // did not clear them would show.
    #[cfg(feature = "nvme-stale-frames")]
    {
        // SAFETY: the regions are the kernel's copy of the hand-off's, and
        // the map was proved before the tracker was built (`kernel_main`).
        let filled = unsafe {
            crate::dma::dirty(physical, memory.regions.regions(), &mut memory.tracker, 3)
        };
        let mut line = crate::acpi::Line::new("BISMUTH KERNEL NVME STALE frames=");
        line.push_decimal(filled as u64);
        crate::print_line(serial, &line);
    }
    let mut frames = match admin_frames(memory, physical) {
        Ok(frames) => frames,
        Err(error) => {
            crate::print_line(serial, &nvme::frames_error_line(reached.at, error));
            return;
        }
    };
    let mut brought = nvme::bring_up(
        &mut Controller(&registers),
        config,
        &mut frames,
        &mut pair,
        reached,
        &Clock(clock),
    );
    brought.in_use = memory.tracker.counts().in_use;
    crate::print_line(serial, &nvme::enable_line(&brought));
    if let Some(line) = nvme::identify_line(&brought) {
        crate::print_line(serial, &line);
    }
    if let Left::Disabled { reset, master } = brought.left {
        let taken = Taken {
            at: reached.at,
            reset,
            master,
        };
        crate::print_line(serial, &nvme::reset_line(&taken));
    }
    driver.admin = Some(Admin {
        at: reached.at,
        registers,
        pair,
        frames,
        enabled: brought.left == Left::Enabled,
    });
}

/// The three frames lent to the controller: its admin submission queue,
/// its admin completion queue and the buffer its Identify data goes to.
pub struct AdminFrames {
    pub submission: DeviceFrame,
    pub completion: DeviceFrame,
    pub data: DeviceFrame,
}

impl AdminMemory for AdminFrames {
    fn submission_queue(&self) -> u64 {
        self.submission.physical()
    }

    fn completion_queue(&self) -> u64 {
        self.completion.physical()
    }

    fn data_buffer(&self) -> u64 {
        self.data.physical()
    }

    fn write_submission(&mut self, slot: u16, entry: &[u8; 64]) -> Option<()> {
        let start = usize::from(slot).checked_mul(64)?;
        // The whole entry or nothing: a slot's 64 bytes start on a multiple
        // of 64, so they lie wholly inside the frame or wholly outside it.
        start.checked_add(64).filter(|&end| end <= 4096)?;
        let (dwords, _) = entry.as_chunks::<4>();
        for (at, dword) in (start..).step_by(4).zip(dwords) {
            self.submission.write_u32(at, u32::from_le_bytes(*dword))?;
        }
        Some(())
    }

    fn read_completion_dword(&mut self, slot: u16, dword: usize) -> u32 {
        // One aligned volatile load; the order of the four is
        // `nvme::read_completion`'s.
        usize::from(slot)
            .checked_mul(16)
            .filter(|_| dword < 4)
            .and_then(|start| self.completion.read_u32(start + dword * 4))
            .unwrap_or(0)
    }
    unsafe fn data(&self) -> &[u8; 4096] {
        // SAFETY: the trait's contract, which the caller keeps: the
        // controller writes the buffer no more while the reference lives.
        unsafe { self.data.settled() }
    }
}

/// The controller's register block, mapped; read by
/// `nvme::read_registers`, `nvme::reset` and `nvme::bring_up`, and written
/// by `nvme::reset` and `nvme::bring_up`, at their fixed offsets.
struct Controller<'a>(&'a device::Registers);

impl nvme::Controller for Controller<'_> {
    fn read(&mut self, offset: u64) -> Result<u32, DeviceError> {
        // SAFETY: the registers are the controller's block, mapped whole
        // from its sized first address register, with memory decoding on.
        // Only the steps of `nvme` read through this: CAP (two 32-bit
        // halves), VS, CC, CSTS, AQA and ASQ and ACQ (each as two 32-bit
        // halves), as aligned 32-bit reads, which NVM Express 1.4, section
        // 3, "Controller Registers", allows for every register. Their
        // fields are read-only, read and written by software, or, in CSTS,
        // cleared by writing ones; none is cleared by reading (the same
        // section's register definitions, checked against its text). The
        // doorbells, which the host should not read (3.1.24), are never
        // read. The specification was not found to say in so many words
        // that reading them has no other effect. `read_u32` refuses an
        // offset outside the block or unaligned. Nothing else drives the
        // controller: the firmware's boot services have ended.
        unsafe { self.0.read_u32(offset) }
    }

    fn write(&mut self, offset: u64, value: u32) -> Result<(), DeviceError> {
        // SAFETY: the registers are the controller's block, mapped as for
        // `read`; every write is an aligned 32-bit store to one register
        // (section 3). `nvme::reset` writes only CC (14h, 3.1.5), once,
        // with the value `Configuration::disabling` gives of the CC it read
        // just before: EN cleared, which resets the controller (3.1.5, EN;
        // 7.3.2), SHN cleared to "no notification; no effect", every other
        // bit as read, so none of AMS, MPS, CSS, IOSQES and IOCQES changes
        // while EN is 1; only when EN read 1 and RDY read 1, clearing EN
        // while RDY is 0 having undefined results (3.1.5, EN). The kernel
        // has no command of its own outstanding at the first reset, and at
        // a second one, after a failed bring-up, the frames it gave stay
        // the controller's for good, so whatever it still does lands in
        // them. `nvme::bring_up` writes, with EN 0 and RDY 0 as read just
        // before, AQA (24h) with the queue sizes and ASQ (28h) and ACQ
        // (30h), low half first, with the physical addresses of two
        // page-aligned frames lent to the controller (3.1.8 to 3.1.10, to
        // be modified only while EN is 0); CC with its fields and EN 0,
        // then with EN 1, after bus mastering was turned on (3.1.5: AMS,
        // MPS, CSS set before EN; EN set from 0 with RDY 0); and, once RDY
        // reads 1, the admin submission queue's tail doorbell (1000h, with
        // CAP.DSTRD's stride) with the tail after the one entry it placed,
        // and the admin completion queue's head doorbell with the head
        // after the one entry it consumed (3.1.24, 3.1.25): values inside
        // the queues the controller was given, so no write names a slot
        // that is not the kernel's. `write_u32` refuses an offset outside
        // the block or unaligned. Nothing else drives the controller.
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
