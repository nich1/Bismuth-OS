//! The kernel's first look at an NVMe controller, apart from its mapping
//! and reads (`docs/kernel.md`, "Reaching a device"): which function it is
//! (the first the walk kept of class 01, subclass 08, interface 02), its
//! register block from its first address register once sized, the
//! registers read and in what order, and the line, the none line and each
//! error line. `kernel/src/storage.rs` takes the steps; the `bismuth-nvme`
//! library decodes every register. Nothing is written to the controller:
//! no reset, no enable, no queues, no command.
//!
//! This file has no hardware code, so `xtask` also compiles it on the
//! development machine (with `#[path]`) and runs the tests at the bottom.

// `xtask` tests the decisions; some items only the kernel uses.
#![cfg_attr(test, allow(dead_code))]

use bismuth_nvme::{Capabilities, Configuration, ControllerStatus, Version, register};
use bismuth_pci::Bar;

use crate::acpi::Line;
use crate::found::{self, ConfigError, Found, Kept, SizedBar};
use crate::pci::{self, Location};
use crate::space::DeviceError;

/// Mass storage (01), non-volatile memory (08), NVM Express (02): the class
/// code an NVMe controller has (PCI Local Bus Specification 3.0, appendix
/// D, "Class Codes", for 01; subclass 08 and interface 02 from the PCI
/// Code and ID Assignment Specification, written from memory).
pub const CLASS: (u8, u8, u8) = (0x01, 0x08, 0x02);
/// The largest register block mapped: 2 MiB. The registers take 4 KiB and
/// the doorbells follow (NVM Express 1.4, "Register Definition"): with the
/// narrowest stride, the 65,536 queue pairs the specification allows take
/// 512 KiB more. A larger block is refused rather than mapped, since the
/// device area never gives addresses back.
pub const MAX_BLOCK: u64 = 2 << 20;

/// The first function the walk kept with an NVMe controller's class.
pub fn find<B>(kept: &Kept<B>) -> Option<Found> {
    kept.functions()
        .find(|f| (f.class.class, f.class.subclass, f.class.interface) == CLASS)
        .copied()
}

/// A way the step fails. Each is a line of its own; the kernel carries on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NvmeError {
    /// The function's bus is not among the mappings the walk kept.
    NoBus,
    /// Sizing the first address register failed.
    Sizing(ConfigError),
    /// The first address register is not implemented.
    Unimplemented,
    /// The first address register is an I/O one, not memory.
    NotMemory,
    /// The firmware left the first address register at address 0.
    NoAddress,
    /// The register block is larger than [`MAX_BLOCK`], this many bytes.
    TooLarge(u64),
    /// The block could not be mapped, or its pages are not as mapped.
    Map(DeviceError),
    /// The block's mapping took other table frames than planned.
    Frames { planned: u64, taken: u64 },
    /// Turning memory decoding on failed.
    Decoding(ConfigError),
    /// A controller register could not be read: the offsets are the
    /// kernel's own, so this is the kernel's fault.
    Read(DeviceError),
}

/// Where the register block is: from its first address register sized.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Block {
    pub base: u64,
    pub length: u64,
}

/// The register block `sized`, the first address register (NVM Express
/// 1.4, "PCI Header": MLBAR and MUBAR, the controller's registers), names:
/// refused if it is not implemented, is not memory, has no address or is
/// larger than [`MAX_BLOCK`].
pub fn block(sized: &SizedBar) -> Result<Block, NvmeError> {
    let length = sized.size.ok_or(NvmeError::Unimplemented)?;
    let Bar::Memory { base, .. } = sized.bar else {
        return Err(NvmeError::NotMemory);
    };
    if base == 0 {
        return Err(NvmeError::NoAddress);
    }
    if length > MAX_BLOCK {
        return Err(NvmeError::TooLarge(length));
    }
    Ok(Block { base, length })
}

/// The controller's registers, a 32-bit register at a time.
pub trait Controller {
    /// The register `offset` bytes into the block.
    fn read(&mut self, offset: u64) -> Result<u32, DeviceError>;
}

/// The registers read, as read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Values {
    pub capabilities: u64,
    pub version: u32,
    pub configuration: u32,
    pub status: u32,
}

/// Reads CAP, VS, CC and CSTS (NVM Express 1.4, "Register Definition"), in
/// that order, CAP as two 32-bit reads, low half first. Reading them
/// changes nothing on the controller; nothing is written.
pub fn read_registers(controller: &mut impl Controller) -> Result<Values, DeviceError> {
    let cap = register::CAP as u64;
    let low = controller.read(cap)?;
    let high = controller.read(cap + 4)?;
    Ok(Values {
        capabilities: u64::from(high) << 32 | u64::from(low),
        version: controller.read(register::VS as u64)?,
        configuration: controller.read(register::CC as u64)?,
        status: controller.read(register::CSTS as u64)?,
    })
}

/// What the step reached.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reached {
    pub at: Location,
    /// The first address register, as the firmware left it.
    pub bar: Bar,
    pub size: u64,
    pub values: Values,
    /// The table frames the mapping took, and the frames in use after.
    pub frames: u64,
    pub in_use: u64,
}

/// `BISMUTH KERNEL NVME <ssss:bb:dd.f> bar0=<kind>:<address>
/// size=<bytes> version=<major.minor.tertiary> entries=<n>
/// contiguous=<0|1> stride=<bytes> timeout=<ms>ms pages=<bytes>-<bytes>
/// enabled=<0|1> ready=<0|1> fatal=<0|1> frames=<n> in-use=<n>`: where the
/// controller is, its first address register as the firmware left it and
/// the bytes it decodes, then as the library reads them: the version; from
/// CAP the most entries an I/O queue may have (MQES, zero-based, plus one),
/// whether queues must be contiguous (CQR), the doorbell stride (4 <<
/// DSTRD bytes), the time to wait for ready (TO, in 500 ms) and the
/// smallest and largest memory page (MPSMIN, MPSMAX); from CC whether it is
/// enabled (or, for a value the library does not decode, ` cc=<value>` in
/// its place); from CSTS whether it is ready and whether it has had a fatal
/// error; then the table frames the mapping took and the frames in use
/// after it. Where the block is mapped is not on the line: it follows from
/// the device area, and the line must hold its widest figures in
/// [`Line::CAPACITY`].
pub fn line(reached: &Reached) -> Line {
    let values = &reached.values;
    let cap = Capabilities::read(values.capabilities);
    let version = Version::read(values.version);
    let status = ControllerStatus::read(values.status);
    let mut line = Line::new("BISMUTH KERNEL NVME ");
    pci::push_location(&mut line, reached.at).push(" bar0=");
    pci::push_bar(&mut line, reached.bar);
    line.push(" size=")
        .push_hex(reached.size)
        .push(" version=")
        .push_decimal(version.major.into())
        .push(".")
        .push_decimal(version.minor.into())
        .push(".")
        .push_decimal(version.tertiary.into())
        .push(" entries=")
        .push_decimal(u64::from(cap.max_entries) + 1)
        .push(" contiguous=")
        .push_decimal(cap.contiguous_required.into())
        .push(" stride=")
        .push_decimal(4 << cap.doorbell_stride)
        .push(" timeout=")
        .push_decimal(u64::from(cap.timeout) * 500)
        .push("ms pages=")
        .push_decimal(1 << cap.min_page_shift)
        .push("-")
        .push_decimal(1 << cap.max_page_shift);
    match Configuration::decode(values.configuration) {
        Some(configuration) => line
            .push(" enabled=")
            .push_decimal(configuration.enable.into()),
        None => line.push(" cc=").push_hex(values.configuration.into()),
    };
    line.push(" ready=")
        .push_decimal(status.ready.into())
        .push(" fatal=")
        .push_decimal(status.fatal.into())
        .push(" frames=")
        .push_decimal(reached.frames)
        .push(" in-use=")
        .push_decimal(reached.in_use);
    line
}

/// The line when the walk kept no NVMe controller.
pub const NONE: &str =
    "BISMUTH KERNEL NVME none: no function of class 01 08 02 among those the PCI walk kept";

/// `BISMUTH KERNEL NVME ERROR: <ssss:bb:dd.f> ` and what went wrong.
pub fn error_line(at: Location, error: &NvmeError) -> Line {
    let mut line = Line::new("BISMUTH KERNEL NVME ERROR: ");
    pci::push_location(&mut line, at).push(" ");
    match *error {
        NvmeError::NoBus => {
            line.push("its bus is not among the mappings the PCI walk kept");
        }
        NvmeError::Sizing(error) => {
            line.push("sizing its first address register: ");
            found::push_reason(&mut line, &error);
        }
        NvmeError::Unimplemented => {
            line.push("its first address register is not implemented");
        }
        NvmeError::NotMemory => {
            line.push("its first address register is not memory");
        }
        NvmeError::NoAddress => {
            line.push("its first address register has no address");
        }
        NvmeError::TooLarge(bytes) => {
            line.push("its register block is larger than 2 MiB: ")
                .push_hex(bytes);
        }
        NvmeError::Map(error) => {
            line.push("its register block may not be mapped: ");
            pci::push_device(&mut line, error);
        }
        NvmeError::Frames { planned, taken } => {
            line.push("its register block took ")
                .push_decimal(taken)
                .push(" table frames, not the ")
                .push_decimal(planned)
                .push(" planned");
        }
        NvmeError::Decoding(error) => {
            line.push("turning memory decoding on: ");
            found::push_reason(&mut line, &error);
        }
        NvmeError::Read(error) => {
            line.push("its registers may not be read: ");
            pci::push_device(&mut line, error);
        }
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;
    use bismuth_pci::{Class, Width};

    const AT: Location = Location {
        segment: 0,
        bus: 0,
        device: 5,
        function: 0,
    };

    /// QEMU's controller's registers, as `nvme/tests/data/qemu-registers.md`
    /// says they were captured.
    struct Capture {
        bytes: &'static [u8],
        reads: Vec<u64>,
    }

    impl Controller for Capture {
        fn read(&mut self, offset: u64) -> Result<u32, DeviceError> {
            self.reads.push(offset);
            let at = offset as usize;
            let word = self
                .bytes
                .get(at..at + 4)
                .ok_or(DeviceError::Register(offset))?;
            Ok(u32::from_le_bytes(word.try_into().unwrap()))
        }
    }

    fn qemu() -> Capture {
        Capture {
            bytes: include_bytes!("../../nvme/tests/data/qemu-registers.bin"),
            reads: Vec::new(),
        }
    }

    const QEMU_BAR: Bar = Bar::Memory {
        base: 0xC0_0000_0000,
        width: Width::Bits64,
        prefetchable: false,
    };

    #[test]
    fn qemus_controller_gives_its_line() {
        let mut capture = qemu();
        let values = read_registers(&mut capture).expect("read");
        assert_eq!(capture.reads, [0x00, 0x04, 0x08, 0x14, 0x1C]);
        // As the capture's description gives them.
        assert_eq!(
            values,
            Values {
                capabilities: 0x0040_0820_0F01_07FF,
                version: 0x0001_0400,
                configuration: 0x0046_0001,
                status: 0x0000_0001,
            }
        );
        let reached = Reached {
            at: AT,
            bar: QEMU_BAR,
            size: 0x4000,
            values,
            frames: 0,
            in_use: 9,
        };
        assert_eq!(
            line(&reached).as_str(),
            "BISMUTH KERNEL NVME 0000:00:05.0 bar0=m64:0xc000000000 size=0x4000 version=1.4.0 \
             entries=2048 contiguous=1 stride=4 timeout=7500ms pages=4096-65536 enabled=1 \
             ready=1 fatal=0 frames=0 in-use=9"
        );
        // After a reset, disabled and not ready; a value of CC the library
        // does not decode is given as read; another stride, a fatal error.
        let reached = Reached {
            values: Values {
                capabilities: 0x0000_0002_0000_0001,
                version: 0x0002_0001,
                configuration: 0x0000_0000,
                status: 0x0000_0002,
            },
            bar: Bar::Memory {
                base: 0xFEB0_0000,
                width: Width::Bits32,
                prefetchable: true,
            },
            ..reached
        };
        assert_eq!(
            line(&reached).as_str(),
            "BISMUTH KERNEL NVME 0000:00:05.0 bar0=m32p:0xfeb00000 size=0x4000 version=2.0.1 \
             entries=2 contiguous=0 stride=16 timeout=0ms pages=4096-4096 enabled=0 ready=0 \
             fatal=1 frames=0 in-use=9"
        );
        let undecoded = Reached {
            values: Values {
                configuration: 0x0000_0021,
                ..reached.values
            },
            ..reached
        };
        assert!(line(&undecoded).as_str().contains("-4096 cc=0x21 ready=0 "));
        // The longest line, every field at its widest (a block no larger
        // than [`MAX_BLOCK`], which takes at most 3 table frames, and 2^32
        // frames in use, 16 TiB), fits the line type.
        let widest = Reached {
            at: Location {
                segment: 0xFFFF,
                bus: 0xFF,
                device: 0x1F,
                function: 7,
            },
            bar: Bar::Memory {
                base: !0xF,
                width: Width::Reserved(3),
                prefetchable: true,
            },
            size: MAX_BLOCK,
            values: Values {
                capabilities: u64::MAX,
                version: u32::MAX,
                configuration: u32::MAX,
                status: u32::MAX,
            },
            frames: 3,
            in_use: u64::from(u32::MAX),
        };
        let text = line(&widest);
        assert!(text.as_str().ends_with(" frames=3 in-use=4294967295"));
        assert!(text.as_str().contains(" cc=0xffffffff "));
        assert!(
            text.as_str().len() < Line::CAPACITY,
            "{}",
            text.as_str().len()
        );
    }

    #[test]
    fn a_register_the_block_does_not_hold_is_an_error() {
        let mut short = Capture {
            bytes: &[0; 0x14],
            reads: Vec::new(),
        };
        assert_eq!(read_registers(&mut short), Err(DeviceError::Register(0x14)));
    }

    fn found(class: u32) -> crate::pci::Function {
        let mut bytes = [0u8; 64];
        bytes[0..2].copy_from_slice(&0x1B36u16.to_le_bytes());
        bytes[9..12].copy_from_slice(&class.to_le_bytes()[..3]);
        crate::pci::Function { at: AT, bytes }
    }

    #[test]
    fn the_first_function_of_the_class_is_the_controller() {
        let mut kept: Kept<()> = Kept::new();
        assert_eq!(find(&kept), None);
        // Other mass storage: SATA (01 06 01), NVMe's subclass with another
        // interface (01 08 01), another class with interface 02.
        for class in [0x01_06_01, 0x01_08_01, 0x02_08_02, 0x0C_03_30] {
            kept.functions.add(&found(class));
        }
        assert_eq!(find(&kept), None);
        let mut first = found(0x01_08_02);
        first.at.device = 7;
        kept.functions.add(&first);
        let mut second = found(0x01_08_02);
        second.at.device = 9;
        kept.functions.add(&second);
        let controller = find(&kept).expect("one");
        assert_eq!(controller.at.device, 7);
        assert_eq!(
            controller.class,
            Class {
                class: 1,
                subclass: 8,
                interface: 2
            }
        );
    }

    fn sized(bar: Bar, size: Option<u64>) -> SizedBar {
        SizedBar {
            slot: 0,
            bar,
            size,
            command: 0x0006,
        }
    }

    #[test]
    fn the_block_comes_from_the_first_address_register() {
        assert_eq!(
            block(&sized(QEMU_BAR, Some(0x4000))),
            Ok(Block {
                base: 0xC0_0000_0000,
                length: 0x4000
            })
        );
        // 2 MiB is the most; sizes are powers of two, so 4 MiB the least
        // refused.
        assert_eq!(
            block(&sized(QEMU_BAR, Some(0x20_0000))),
            Ok(Block {
                base: 0xC0_0000_0000,
                length: 0x20_0000
            })
        );
        assert_eq!(
            block(&sized(QEMU_BAR, Some(0x40_0000))),
            Err(NvmeError::TooLarge(0x40_0000))
        );
        assert_eq!(block(&sized(QEMU_BAR, None)), Err(NvmeError::Unimplemented));
        assert_eq!(
            block(&sized(Bar::Io { base: 0x6000 }, Some(32))),
            Err(NvmeError::NotMemory)
        );
        let unplaced = Bar::Memory {
            base: 0,
            width: Width::Bits64,
            prefetchable: false,
        };
        assert_eq!(
            block(&sized(unplaced, Some(0x4000))),
            Err(NvmeError::NoAddress)
        );
    }

    #[test]
    fn the_none_line_and_each_error_line() {
        assert_eq!(
            NONE,
            "BISMUTH KERNEL NVME none: no function of class 01 08 02 among those the PCI walk kept"
        );
        let start = "BISMUTH KERNEL NVME ERROR: 0000:00:05.0 ";
        for (error, text) in [
            (
                NvmeError::NoBus,
                "its bus is not among the mappings the PCI walk kept",
            ),
            (
                NvmeError::Sizing(ConfigError::NotRestored {
                    offset: 0x10,
                    wrote: 4,
                    read: 0xFFFF_C004,
                }),
                "sizing its first address register: the register at 0x10 reads 0xffffc004 \
                 after 0x4 was written back",
            ),
            (
                NvmeError::Unimplemented,
                "its first address register is not implemented",
            ),
            (
                NvmeError::NotMemory,
                "its first address register is not memory",
            ),
            (
                NvmeError::NoAddress,
                "its first address register has no address",
            ),
            (
                NvmeError::TooLarge(0x40_0000),
                "its register block is larger than 2 MiB: 0x400000",
            ),
            (
                NvmeError::Map(DeviceError::NoFrame),
                "its register block may not be mapped: no free frame for a table",
            ),
            (
                NvmeError::Map(DeviceError::InMap(0xC000_0000)),
                "its register block may not be mapped: the range shares a 2 MiB block the \
                 map maps at 0xc0000000",
            ),
            // The record's refusals: a block over a device mapped before,
            // such as a bus the walk mapped, and the records full.
            (
                NvmeError::Map(DeviceError::Mapped(0xE000_0000)),
                "its register block may not be mapped: the range overlaps a device mapped \
                 before at 0xe0000000",
            ),
            (
                NvmeError::Map(DeviceError::RecordFull(32)),
                "its register block may not be mapped: the record of device mappings is \
                 full, ranges: 32",
            ),
            (
                NvmeError::Map(DeviceError::TablesFull(16)),
                "its register block may not be mapped: the record of the kernel's table \
                 frames is full, runs: 16",
            ),
            (
                NvmeError::Frames {
                    planned: 0,
                    taken: 1,
                },
                "its register block took 1 table frames, not the 0 planned",
            ),
            (
                NvmeError::Decoding(ConfigError::DecodingOff(0x4)),
                "turning memory decoding on: memory decoding did not turn on: the command \
                 register reads 0x4",
            ),
            (
                NvmeError::Read(DeviceError::Register(0x1C)),
                "its registers may not be read: the register may not be read at 0x1c",
            ),
        ] {
            assert_eq!(error_line(AT, &error).as_str(), format!("{start}{text}"));
        }
    }
}
