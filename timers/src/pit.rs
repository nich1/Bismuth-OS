//! The legacy interval timer: an Intel 8254 programmable interval timer,
//! or its copy in the chipset, with three 16-bit down-counters.
//!
//! The command byte, the counter latch and read-back commands, the status
//! byte and the counting rules come from the Intel 82C54 CHMOS
//! Programmable Interval Timer data sheet, in its sections "Control Word
//! Format", "Counter Latch Command", "Read-Back Command", "Status Byte" and
//! "Mode Definitions". The data sheet gives no ports and no clock: those
//! belong to the PC platform, where the timer sits at ports 40h to 43h and
//! counts at a third of the 14.31818 MHz system oscillator divided by four,
//! 105/88 MHz (1 193 181.8 Hz). The bits of port 61h that gate channel 2
//! and show its output are the chipset's, as in the Intel I/O Controller
//! Hub and Platform Controller Hub data sheets, "NMI Status and Control
//! Register (NMI_SC), I/O 61h".
//!
//! Only binary counting is built: the command byte's BCD bit is always
//! clear, and a command with it set reads as `None`.

use crate::{Error, Rate, Rounding};

/// The port of channel 0's counter, whose output is the timer interrupt
/// (ISA line 0).
pub const CHANNEL_0: u16 = 0x40;
/// The port of channel 1's counter, once used for memory refresh.
pub const CHANNEL_1: u16 = 0x41;
/// The port of channel 2's counter, whose gate and output are bits of
/// [`SYSTEM_CONTROL`].
pub const CHANNEL_2: u16 = 0x42;
/// The port the command byte is written to. It cannot be read.
pub const COMMAND: u16 = 0x43;

/// The rate every channel counts at on a PC: 105/88 MHz, which is
/// 13 125 000 ticks every 11 seconds, about 1 193 181.8 Hz. One tick is
/// 88/105 microseconds, about 838.1 ns.
pub const RATE: Rate = Rate::reduced(13_125_000, 11);

/// One of the three counters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Channel {
    /// Channel 0, the timer interrupt.
    Zero,
    /// Channel 1.
    One,
    /// Channel 2, gated by software through [`SYSTEM_CONTROL`].
    Two,
}

impl Channel {
    /// The port its counter is read and written at.
    pub fn port(self) -> u16 {
        match self {
            Channel::Zero => CHANNEL_0,
            Channel::One => CHANNEL_1,
            Channel::Two => CHANNEL_2,
        }
    }

    /// Bits 7:6 of a command: SC1 and SC0.
    fn bits(self) -> u8 {
        match self {
            Channel::Zero => 0b00,
            Channel::One => 0b01,
            Channel::Two => 0b10,
        }
    }

    fn read(bits: u8) -> Option<Channel> {
        match bits {
            0b00 => Some(Channel::Zero),
            0b01 => Some(Channel::One),
            0b10 => Some(Channel::Two),
            _ => None,
        }
    }
}

/// Which bytes of the count a read or write moves, bits 5:4 (RW1, RW0) of
/// a command. The fourth value, 00, is the counter latch command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    /// The low byte only: 01.
    Low,
    /// The high byte only: 10.
    High,
    /// The low byte, then the high byte: 11.
    LowThenHigh,
}

impl Access {
    fn bits(self) -> u8 {
        match self {
            Access::Low => 0b01,
            Access::High => 0b10,
            Access::LowThenHigh => 0b11,
        }
    }

    fn read(bits: u8) -> Option<Access> {
        match bits {
            0b01 => Some(Access::Low),
            0b10 => Some(Access::High),
            0b11 => Some(Access::LowThenHigh),
            _ => None,
        }
    }
}

/// How a counter counts, bits 3:1 (M2, M1, M0) of a command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Mode 0, interrupt on terminal count: the output goes low when the
    /// command is written and high once the count reaches zero, then stays
    /// high. A count of N makes the output go high N + 1 clock ticks after
    /// the count is written, while the gate is high. 000.
    InterruptOnTerminalCount,
    /// Mode 1, a one-shot started by a rise of the gate. 001.
    OneShot,
    /// Mode 2, rate generator: a pulse one tick long every N ticks. A
    /// count of 1 is not allowed. 010 (110 also selects it).
    RateGenerator,
    /// Mode 3, square wave: high for half of every N ticks, low for the
    /// other half; for an odd N, high for (N + 1) / 2 ticks and low for
    /// (N - 1) / 2. 011 (111 also selects it).
    SquareWave,
    /// Mode 4, a strobe started by writing the count. 100.
    SoftwareStrobe,
    /// Mode 5, a strobe started by a rise of the gate. 101.
    HardwareStrobe,
}

impl Mode {
    fn bits(self) -> u8 {
        match self {
            Mode::InterruptOnTerminalCount => 0b000,
            Mode::OneShot => 0b001,
            Mode::RateGenerator => 0b010,
            Mode::SquareWave => 0b011,
            Mode::SoftwareStrobe => 0b100,
            Mode::HardwareStrobe => 0b101,
        }
    }

    /// Reads the three mode bits. `alias` says whether 110 and 111, which
    /// the counter takes as modes 2 and 3, are accepted.
    fn read(bits: u8, alias: bool) -> Option<Mode> {
        match bits {
            0b000 => Some(Mode::InterruptOnTerminalCount),
            0b001 => Some(Mode::OneShot),
            0b010 => Some(Mode::RateGenerator),
            0b011 => Some(Mode::SquareWave),
            0b100 => Some(Mode::SoftwareStrobe),
            0b101 => Some(Mode::HardwareStrobe),
            0b110 if alias => Some(Mode::RateGenerator),
            0b111 if alias => Some(Mode::SquareWave),
            _ => None,
        }
    }
}

/// A byte written to [`COMMAND`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    /// Sets a counter's mode and how its count is written; the count
    /// follows on the counter's port ("Control Word Format").
    Program {
        /// The counter.
        channel: Channel,
        /// Which bytes of the count follow.
        access: Access,
        /// How it counts.
        mode: Mode,
    },
    /// Freezes a counter's count for reading, while it keeps counting
    /// ("Counter Latch Command"): bits 7:6 the counter, bits 5:4 zero.
    Latch(Channel),
    /// Freezes the count, the status, or both, of any of the counters at
    /// once ("Read-Back Command"): bits 7:6 are 11, bit 5 clear latches
    /// the count, bit 4 clear latches the status, bits 3, 2 and 1 select
    /// counters 2, 1 and 0, and bit 0 is zero.
    ReadBack {
        /// Latch the counts.
        count: bool,
        /// Latch the status bytes.
        status: bool,
        /// Channel 0 is one of those latched.
        channel_0: bool,
        /// Channel 1 is one of those latched.
        channel_1: bool,
        /// Channel 2 is one of those latched.
        channel_2: bool,
    },
}

impl Command {
    /// The command programming channel 0 as the periodic timer interrupt:
    /// rate generator, low then high byte (34h).
    pub const TIMER_INTERRUPT: Command = Command::Program {
        channel: Channel::Zero,
        access: Access::LowThenHigh,
        mode: Mode::RateGenerator,
    };

    /// The command programming channel 2 to time one interval: interrupt
    /// on terminal count, low then high byte (B0h).
    pub const CHANNEL_2_INTERVAL: Command = Command::Program {
        channel: Channel::Two,
        access: Access::LowThenHigh,
        mode: Mode::InterruptOnTerminalCount,
    };

    /// The byte to write.
    pub fn encode(self) -> u8 {
        match self {
            Command::Program {
                channel,
                access,
                mode,
            } => channel.bits() << 6 | access.bits() << 4 | mode.bits() << 1,
            Command::Latch(channel) => channel.bits() << 6,
            Command::ReadBack {
                count,
                status,
                channel_0,
                channel_1,
                channel_2,
            } => {
                0b1100_0000
                    | u8::from(!count) << 5
                    | u8::from(!status) << 4
                    | u8::from(channel_2) << 3
                    | u8::from(channel_1) << 2
                    | u8::from(channel_0) << 1
            }
        }
    }

    /// Reads a command byte. `None` for a byte [`Command::encode`] never
    /// makes: BCD counting (bit 0 set), the mode aliases 110 and 111, or a
    /// read-back with its reserved bit 0 set.
    pub fn decode(byte: u8) -> Option<Command> {
        let select = byte >> 6;
        if byte & 1 != 0 {
            return None;
        }
        if select == 0b11 {
            return Some(Command::ReadBack {
                count: byte & 1 << 5 == 0,
                status: byte & 1 << 4 == 0,
                channel_2: byte & 1 << 3 != 0,
                channel_1: byte & 1 << 2 != 0,
                channel_0: byte & 1 << 1 != 0,
            });
        }
        let channel = Channel::read(select)?;
        let rw = byte >> 4 & 0b11;
        if rw == 0 {
            // The counter latch command; bits 3:0 do not matter to the
            // counter, but the encoder leaves them clear.
            return (byte & 0x0F == 0).then_some(Command::Latch(channel));
        }
        Some(Command::Program {
            channel,
            access: Access::read(rw)?,
            mode: Mode::read(byte >> 1 & 0b111, false)?,
        })
    }
}

/// A counter's status byte, read from its port after a read-back command
/// that latched the status ("Status Byte"): bit 7 the output pin, bit 6
/// null count (a count was written but not yet loaded), bits 5:0 the
/// command's last six bits as programmed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Status {
    /// The output pin is high.
    pub output: bool,
    /// The last count written has not been loaded into the counter yet, so
    /// a count read now would not reflect it.
    pub null_count: bool,
    /// How the count is read and written.
    pub access: Access,
    /// How it counts.
    pub mode: Mode,
    /// It counts in binary-coded decimal, which this library never sets.
    pub bcd: bool,
}

impl Status {
    /// Reads a status byte. The mode aliases 110 and 111 read as modes 2
    /// and 3, as the counter treats them. `None` only for access bits 00,
    /// which programming never leaves.
    pub fn decode(byte: u8) -> Option<Status> {
        Some(Status {
            output: byte & 1 << 7 != 0,
            null_count: byte & 1 << 6 != 0,
            access: Access::read(byte >> 4 & 0b11)?,
            mode: Mode::read(byte >> 1 & 0b111, true)?,
            bcd: byte & 1 != 0,
        })
    }

    /// The byte that reads as this status, with the modes' own encodings.
    pub fn encode(self) -> u8 {
        u8::from(self.output) << 7
            | u8::from(self.null_count) << 6
            | self.access.bits() << 4
            | self.mode.bits() << 1
            | u8::from(self.bcd)
    }
}

/// The count of a periodic mode (rate generator or square wave): 2 to
/// 65536 ticks between pulses. The data sheet forbids a count of 1 in
/// these modes; a written count of 0 means 65536.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Divisor(u32);

impl Divisor {
    /// The smallest count a periodic mode takes.
    pub const MIN: u32 = 2;
    /// The largest count: 65536, written as 0.
    pub const MAX: u32 = 65_536;

    /// A count of `ticks`, if it is 2 to 65536.
    pub fn new(ticks: u32) -> Result<Divisor, Error> {
        if (Divisor::MIN..=Divisor::MAX).contains(&ticks) {
            Ok(Divisor(ticks))
        } else {
            Err(Error::CountOutOfRange)
        }
    }

    /// The count nearest to giving `hz` pulses a second: the timer's rate
    /// divided by `hz`, `13 125 000 / (11 * hz)`, rounded to the nearest
    /// whole count (halves up). Fails with [`Error::ZeroRate`] for 0 Hz
    /// and [`Error::RateOutOfRange`] when `hz` lies outside the rates a
    /// count of 65536 and a count of 2 give (about 18.2 Hz and 596 590.9
    /// Hz), so for 1 to 18 Hz and from 596 591 Hz up. [`Divisor::rate`]
    /// gives the rate the count really produces.
    pub fn for_rate(hz: u32) -> Result<Divisor, Error> {
        if hz == 0 {
            return Err(Error::ZeroRate);
        }
        // The count is `RATE.ticks / (RATE.seconds * hz)`, which must lie
        // in MIN..=MAX before rounding.
        let wanted = u128::from(RATE.seconds()).saturating_mul(u128::from(hz));
        let ticks = u128::from(RATE.ticks());
        let fastest = wanted.saturating_mul(u128::from(Divisor::MIN));
        let slowest = wanted.saturating_mul(u128::from(Divisor::MAX));
        if fastest > ticks || slowest < ticks {
            return Err(Error::RateOutOfRange);
        }
        let count = crate::rate::divide(ticks, wanted, Rounding::Nearest)?;
        let count = u32::try_from(count).map_err(|_| Error::RateOutOfRange)?;
        Divisor::new(count).map_err(|_| Error::RateOutOfRange)
    }

    /// The count a written value means: 0 is 65536. `None` for 1, which
    /// the periodic modes do not allow.
    pub fn decode(written: u16) -> Option<Divisor> {
        match written {
            0 => Some(Divisor(Divisor::MAX)),
            1 => None,
            ticks => Some(Divisor(u32::from(ticks))),
        }
    }

    /// The value to write, low byte then high byte: the count, with 65536
    /// written as 0.
    pub fn encode(self) -> u16 {
        self.0 as u16
    }

    /// The count in ticks.
    pub fn ticks(self) -> u32 {
        self.0
    }

    /// The rate of pulses this count gives, exactly: 13 125 000 every
    /// `11 * count` seconds.
    pub fn rate(self) -> Rate {
        // `11 * 65536` fits in 32 bits, and neither part is zero.
        let seconds = RATE.seconds().saturating_mul(self.0);
        Rate::new(RATE.ticks(), seconds).unwrap_or(RATE)
    }
}

/// The value to write to channel 2 in [`Mode::InterruptOnTerminalCount`]
/// for a count of `ticks`, 1 to 65536 (65536 is written as 0). The output
/// goes high `ticks` + 1 clock pulses after the write, so the time from
/// the write is between `ticks` and `ticks` + 1 periods, not exactly
/// `ticks`.
pub fn interval_count(ticks: u32) -> Result<u16, Error> {
    if (1..=Divisor::MAX).contains(&ticks) {
        Ok(ticks as u16)
    } else {
        Err(Error::CountOutOfRange)
    }
}

/// The ticks a value written by [`interval_count`] times: 0 is 65536.
pub fn interval_ticks(written: u16) -> u32 {
    match written {
        0 => Divisor::MAX,
        ticks => u32::from(ticks),
    }
}

/// The count of ticks nearest to `nanoseconds` for [`interval_count`],
/// rounded as asked. Fails with [`Error::CountOutOfRange`] when it is not 1
/// to 65536 (about 54.9 ms at most).
pub fn interval_for(nanoseconds: u64, rounding: Rounding) -> Result<u32, Error> {
    let ticks = RATE.to_ticks(nanoseconds, rounding)?;
    match u32::try_from(ticks) {
        Ok(ticks) if (1..=Divisor::MAX).contains(&ticks) => Ok(ticks),
        _ => Err(Error::CountOutOfRange),
    }
}

/// A latched count read from a counter's port, low byte first.
pub fn count(low: u8, high: u8) -> u16 {
    u16::from_le_bytes([low, high])
}

/// The system control port, 61h, also called port B: on write, bit 0 is
/// channel 2's gate and bit 1 lets its output drive the speaker; on read,
/// bit 5 is channel 2's output.
pub const SYSTEM_CONTROL: u16 = 0x61;
/// Bit 0 of [`SYSTEM_CONTROL`]: channel 2's gate. Channel 2 counts only
/// while it is set.
pub const GATE_2: u8 = 1 << 0;
/// Bit 1 of [`SYSTEM_CONTROL`]: channel 2's output drives the speaker.
pub const SPEAKER: u8 = 1 << 1;
/// Bit 5 of [`SYSTEM_CONTROL`], read only: channel 2's output.
pub const OUTPUT_2: u8 = 1 << 5;
/// The bits of [`SYSTEM_CONTROL`] a write keeps from the value read: bits
/// 3 and 2, which enable or mask two sources of non-maskable interrupts.
/// Bits 7:4 report status and are written as zero.
pub const KEEP: u8 = 0b0000_1100;

/// The value to write to [`SYSTEM_CONTROL`] to open channel 2's gate with
/// the speaker off, given the value read from it.
pub fn gate_on(read: u8) -> u8 {
    read & KEEP | GATE_2
}

/// The value to write to [`SYSTEM_CONTROL`] to close channel 2's gate with
/// the speaker off, given the value read from it.
pub fn gate_off(read: u8) -> u8 {
    read & KEEP
}

/// Whether a value read from [`SYSTEM_CONTROL`] shows channel 2's gate
/// open.
pub fn gate_is_on(read: u8) -> bool {
    read & GATE_2 != 0
}

/// Whether a value read from [`SYSTEM_CONTROL`] shows channel 2's output
/// high: in [`Mode::InterruptOnTerminalCount`], that its count has run
/// out.
pub fn output_is_high(read: u8) -> bool {
    read & OUTPUT_2 != 0
}
