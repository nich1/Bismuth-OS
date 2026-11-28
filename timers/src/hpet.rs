//! The high precision event timer (HPET): one main counter that counts up
//! at a fixed rate, and 3 to 32 timers that each raise an interrupt when
//! the counter reaches their comparator.
//!
//! The layouts come from the IA-PC HPET (High Precision Event Timers)
//! Specification, revision 1.0a: the ACPI table from section 3.2.4 "The
//! ACPI 2.0 HPET Description Table (HPET)", and the registers from section
//! 2.3, under the headings named at each item ("Register Overview" for the
//! map of offsets). The registers are 64 bits wide and sit in memory at
//! the address the table gives. The table's base address is an ACPI generic
//! address structure (ACPI specification 6.5, section 5.2.3.2).
//!
//! The table reader checks the ACPI header and checksum with
//! [`bismuth_acpi::Table`], as `bismuth-pci` does for its table.

use crate::{Error, Rate};
use bismuth_acpi::Table;

// Section 2.3, "Register Overview", gives the offsets below.

/// The general capabilities and ID register.
pub const CAPABILITIES: usize = 0x000;
/// The general configuration register.
pub const CONFIGURATION: usize = 0x010;
/// The general interrupt status register.
pub const INTERRUPT_STATUS: usize = 0x020;
/// The main counter value register.
pub const MAIN_COUNTER: usize = 0x0F0;
/// The bytes the registers of one block take, timers included.
pub const REGISTERS_SIZE: usize = 0x400;
/// The longest counter period, in femtoseconds: 100 ns, so the counter
/// runs at 10 MHz or faster (section 2.3, "General Capabilities and ID
/// Register", COUNTER_CLK_PERIOD).
pub const MAX_PERIOD: u32 = 100_000_000;

// Timer N's registers start at 100h + 20h * N.
const TIMERS_AT: usize = 0x100;
const TIMER_STRIDE: usize = 0x20;
const LAST_TIMER: u8 = 31;

/// One of a block's timers, 0 to 31.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timer(u8);

impl Timer {
    /// Timer `number`, if it is 0 to 31. [`Capabilities::timer`] also
    /// checks it against the block's own count.
    pub fn new(number: u8) -> Result<Timer, Error> {
        if number <= LAST_TIMER {
            Ok(Timer(number))
        } else {
            Err(Error::NoSuchTimer)
        }
    }

    /// Its number.
    pub fn number(self) -> u8 {
        self.0
    }

    fn base(self) -> usize {
        // At most 100h + 20h * 31 = 4E0h.
        TIMERS_AT.saturating_add(TIMER_STRIDE.saturating_mul(usize::from(self.0)))
    }

    /// The offset of its configuration and capability register: 100h +
    /// 20h * N.
    pub fn configuration(self) -> usize {
        self.base()
    }

    /// The offset of its comparator value register: 108h + 20h * N.
    pub fn comparator(self) -> usize {
        self.base().saturating_add(0x08)
    }

    /// The offset of its message interrupt route register: 110h + 20h * N.
    pub fn message_route(self) -> usize {
        self.base().saturating_add(0x10)
    }

    /// Its bit in the general interrupt status register.
    pub fn status_bit(self) -> u64 {
        1 << self.0
    }
}

/// The general capabilities and ID register (section 2.3, "General
/// Capabilities and ID Register"), read only: bits 7:0 the revision, 12:8 the number of the last timer, bit 13 a
/// 64-bit counter, bit 15 legacy replacement routing, 31:16 the vendor's
/// PCI ID, 63:32 the counter's period in femtoseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Capabilities {
    /// The revision of the function implemented.
    pub revision: u8,
    /// The number of the last timer: one less than the count.
    pub last_timer: u8,
    /// The main counter is 64 bits wide; otherwise 32.
    pub counter_64bit: bool,
    /// The block can take over the interrupt lines of the interval timer
    /// and the real-time clock.
    pub legacy_route: bool,
    /// The PCI vendor ID of the block's maker.
    pub vendor: u16,
    /// The time between counter increments, in femtoseconds: 1 to
    /// [`MAX_PERIOD`].
    pub period: u32,
}

impl Capabilities {
    /// Reads the register. Fails with [`Error::ZeroPeriod`] or
    /// [`Error::PeriodTooLong`] when the period is 0 or above
    /// [`MAX_PERIOD`]. Bit 14 is reserved and ignored.
    pub fn read(value: u64) -> Result<Capabilities, Error> {
        let period = (value >> 32) as u32;
        check_period(period)?;
        Ok(Capabilities {
            revision: value as u8,
            last_timer: (value >> 8 & 0x1F) as u8,
            counter_64bit: value & 1 << 13 != 0,
            legacy_route: value & 1 << 15 != 0,
            vendor: (value >> 16) as u16,
            period,
        })
    }

    /// The value that reads as these capabilities, bit 14 clear.
    pub fn encode(self) -> u64 {
        u64::from(self.period) << 32
            | u64::from(self.vendor) << 16
            | u64::from(self.legacy_route) << 15
            | u64::from(self.counter_64bit) << 13
            | u64::from(self.last_timer & 0x1F) << 8
            | u64::from(self.revision)
    }

    /// How many timers the block has: 1 to 32.
    pub fn timers(self) -> u8 {
        (self.last_timer & 0x1F).saturating_add(1)
    }

    /// Timer `number`, if the block has it.
    pub fn timer(self, number: u8) -> Result<Timer, Error> {
        if number < self.timers() {
            Timer::new(number)
        } else {
            Err(Error::NoSuchTimer)
        }
    }

    /// The main counter's rate: 10^15 ticks every `period` seconds. For a
    /// value built by hand with a period [`Capabilities::read`] would have
    /// refused, it is 1 Hz instead; use [`period_rate`] to get the error.
    pub fn rate(self) -> Rate {
        period_rate(self.period).unwrap_or(Rate::reduced(1, 1))
    }
}

/// The rate of a counter whose period is `period` femtoseconds, checked as
/// [`Capabilities::read`] checks it.
pub fn period_rate(period: u32) -> Result<Rate, Error> {
    check_period(period)?;
    Rate::new(1_000_000_000_000_000, period)
}

fn check_period(period: u32) -> Result<(), Error> {
    match period {
        0 => Err(Error::ZeroPeriod),
        p if p > MAX_PERIOD => Err(Error::PeriodTooLong),
        _ => Ok(()),
    }
}

/// The general configuration register (section 2.3, "General
/// Configuration Register"): bit 0 runs the main counter and lets timers
/// interrupt, bit 1 turns on legacy replacement routing. The other bits
/// are reserved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Configuration {
    /// The main counter runs and timers may interrupt (ENABLE_CNF).
    pub enabled: bool,
    /// Timer 0 takes the interval timer's line and timer 1 the real-time
    /// clock's (LEG_RT_CNF).
    pub legacy_route: bool,
}

impl Configuration {
    const WRITABLE: u64 = 0b11;

    /// Reads the two bits.
    pub fn decode(value: u64) -> Configuration {
        Configuration {
            enabled: value & 1 != 0,
            legacy_route: value & 1 << 1 != 0,
        }
    }

    /// The value to write: the value read, `read`, with bits 1:0 replaced,
    /// so its reserved bits are written back as they were.
    pub fn apply(self, read: u64) -> u64 {
        read & !Configuration::WRITABLE
            | u64::from(self.legacy_route) << 1
            | u64::from(self.enabled)
    }
}

/// Whether a value read from the general interrupt status register shows
/// `timer`'s level-triggered interrupt active (section 2.3, "General
/// Interrupt Status Register").
pub fn interrupt_active(status: u64, timer: Timer) -> bool {
    status & timer.status_bit() != 0
}

/// The value to write to the general interrupt status register to clear
/// `timer`'s level-triggered interrupt: a 1 in its bit clears it, a 0
/// leaves the others alone (section 2.3, "General Interrupt Status
/// Register").
pub fn acknowledge(timer: Timer) -> u64 {
    timer.status_bit()
}

/// How far the main counter moved between two readings, `earlier` and
/// `later`, taken less than one full turn of the counter apart. A 32-bit
/// counter turns over every 2^32 ticks (about 4.3 s at 1 GHz, 7 minutes at
/// 10 MHz), so the difference is taken modulo 2^32 for it and modulo 2^64
/// for a 64-bit one. Wrapping is the point here: the counter itself wraps.
pub fn elapsed(earlier: u64, later: u64, counter_64bit: bool) -> u64 {
    let difference = later.wrapping_sub(earlier);
    if counter_64bit {
        difference
    } else {
        difference & u64::from(u32::MAX)
    }
}

/// What a timer can do: the read-only bits of its configuration and
/// capability register (section 2.3, "Timer N Configuration and
/// Capability Register"): bit 4 periodic mode, bit 5 a 64-bit comparator,
/// bit 15 message (FSB) delivery, bits 63:32 the I/O APIC
/// inputs it can be routed to, one bit each.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimerCapabilities {
    /// It can run periodically (Tn_PER_INT_CAP).
    pub periodic: bool,
    /// Its comparator is 64 bits wide (Tn_SIZE_CAP).
    pub comparator_64bit: bool,
    /// It can deliver its interrupt as a message (Tn_FSB_INT_DEL_CAP).
    pub message: bool,
    /// The I/O APIC inputs it can be routed to: bit N for input N
    /// (Tn_INT_ROUTE_CAP).
    pub routes: u32,
}

impl TimerCapabilities {
    /// Reads them from the register's value.
    pub fn read(value: u64) -> TimerCapabilities {
        TimerCapabilities {
            periodic: value & 1 << 4 != 0,
            comparator_64bit: value & 1 << 5 != 0,
            message: value & 1 << 15 != 0,
            routes: (value >> 32) as u32,
        }
    }

    /// The value with these bits and nothing else set.
    pub fn encode(self) -> u64 {
        u64::from(self.routes) << 32
            | u64::from(self.message) << 15
            | u64::from(self.comparator_64bit) << 5
            | u64::from(self.periodic) << 4
    }
}

/// How a timer signals its interrupt (Tn_INT_TYPE_CNF, bit 1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trigger {
    /// On an edge: bit 1 clear.
    Edge,
    /// On a level, held until cleared in the interrupt status register:
    /// bit 1 set.
    Level,
}

/// The writable bits of a timer's configuration and capability register
/// (section 2.3, "Timer N Configuration and Capability Register").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimerConfiguration {
    /// Edge or level (bit 1).
    pub trigger: Trigger,
    /// It may interrupt (Tn_INT_ENB_CNF, bit 2).
    pub enabled: bool,
    /// It runs periodically rather than once (Tn_TYPE_CNF, bit 3).
    pub periodic: bool,
    /// The next comparator write sets the periodic accumulator directly
    /// (Tn_VAL_SET_CNF, bit 6).
    pub set_value: bool,
    /// A 64-bit timer acts as a 32-bit one (Tn_32MODE_CNF, bit 8).
    pub force_32bit: bool,
    /// The I/O APIC input it interrupts on, 0 to 31 (Tn_INT_ROUTE_CNF,
    /// bits 13:9).
    pub route: u8,
    /// It delivers its interrupt as a message instead (Tn_FSB_EN_CNF, bit
    /// 14).
    pub message: bool,
}

impl TimerConfiguration {
    const WRITABLE: u64 = 1 << 1 | 1 << 2 | 1 << 3 | 1 << 6 | 1 << 8 | 0x1F << 9 | 1 << 14;

    /// Reads the writable bits of the register's value.
    pub fn decode(value: u64) -> TimerConfiguration {
        TimerConfiguration {
            trigger: if value & 1 << 1 != 0 {
                Trigger::Level
            } else {
                Trigger::Edge
            },
            enabled: value & 1 << 2 != 0,
            periodic: value & 1 << 3 != 0,
            set_value: value & 1 << 6 != 0,
            force_32bit: value & 1 << 8 != 0,
            route: (value >> 9 & 0x1F) as u8,
            message: value & 1 << 14 != 0,
        }
    }

    /// The value to write: the value read, `read`, with the writable bits
    /// replaced, so the read-only and reserved bits are written back as
    /// they were. Checks the configuration against what the register says
    /// the timer can do: periodic mode only if it has it
    /// ([`Error::PeriodicNotSupported`]), message delivery only if it has
    /// it ([`Error::MessageNotSupported`]), and, without message delivery,
    /// an input listed in its routes ([`Error::RouteNotAllowed`], also for
    /// a route above 31).
    pub fn apply(self, read: u64) -> Result<u64, Error> {
        let can = TimerCapabilities::read(read);
        if self.periodic && !can.periodic {
            return Err(Error::PeriodicNotSupported);
        }
        if self.message && !can.message {
            return Err(Error::MessageNotSupported);
        }
        if self.route > LAST_TIMER {
            return Err(Error::RouteNotAllowed);
        }
        if !self.message && can.routes & 1 << self.route == 0 {
            return Err(Error::RouteNotAllowed);
        }
        Ok(read & !TimerConfiguration::WRITABLE
            | u64::from(self.message) << 14
            | u64::from(self.route) << 9
            | u64::from(self.force_32bit) << 8
            | u64::from(self.set_value) << 6
            | u64::from(self.periodic) << 3
            | u64::from(self.enabled) << 2
            | u64::from(self.trigger == Trigger::Level) << 1)
    }
}

// Section 3.2.4: the table is 56 bytes; after the 36-byte ACPI header come
// the event timer block ID at 36, the base address at 40 (a 12-byte
// generic address structure), the HPET number at 52, the minimum clock
// tick at 53 and the page protection at 55.
const TABLE_SIZE: usize = 56;

/// What the firmware guarantees about the rest of the page the registers
/// are in (section 3.2.4, bits 3:0 of the page protection byte).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PageProtection {
    /// 0: no guarantee.
    None,
    /// 1: nothing else is in the 4 KiB page.
    Page4K,
    /// 2: nothing else is in the 64 KiB around it.
    Page64K,
    /// 3 to 15: reserved values.
    Reserved(u8),
}

/// A checked HPET table (section 3.2.4, signature `HPET`).
#[derive(Debug, Clone, Copy)]
pub struct Description<'a> {
    table: Table<'a>,
    /// The event timer block ID, a copy of bits 31:0 of the capabilities
    /// register.
    block_id: u32,
    /// The physical address of the registers.
    base: u64,
}

impl<'a> Description<'a> {
    /// Checks the HPET table at the start of `bytes`: the ACPI table, its
    /// signature, its length (at least 56 bytes) and that its registers
    /// are in memory, address space 0 of the generic address structure.
    pub fn read(bytes: &'a [u8]) -> Result<Self, Error> {
        let table = Table::read(bytes).map_err(Error::Table)?;
        if &table.signature() != b"HPET" {
            return Err(Error::BadSignature);
        }
        let fixed = table
            .bytes()
            .first_chunk::<TABLE_SIZE>()
            .ok_or(Error::Truncated)?;
        // ACPI 6.5, section 5.2.3.2: address space ID at 0 (0 for system
        // memory), register width at 1, bit offset at 2, access size at 3,
        // address at 4.
        let [space, ..] = get::<1>(fixed, 40);
        if space != 0 {
            return Err(Error::BaseNotInMemory);
        }
        Ok(Description {
            table,
            block_id: u32::from_le_bytes(get(fixed, 36)),
            base: u64::from_le_bytes(get(fixed, 44)),
        })
    }

    /// The table itself.
    pub fn table(&self) -> Table<'a> {
        self.table
    }

    /// The event timer block ID as stored, laid out as bits 31:0 of the
    /// capabilities register.
    pub fn block_id(&self) -> u32 {
        self.block_id
    }

    /// The hardware revision, bits 7:0 of the block ID.
    pub fn revision(&self) -> u8 {
        self.block_id as u8
    }

    /// The number of the last comparator in the block, bits 12:8 of the
    /// block ID: one less than the count of timers.
    pub fn last_timer(&self) -> u8 {
        (self.block_id >> 8 & 0x1F) as u8
    }

    /// The main counter is 64 bits wide, bit 13 of the block ID.
    pub fn counter_64bit(&self) -> bool {
        self.block_id & 1 << 13 != 0
    }

    /// Legacy replacement routing is possible, bit 15 of the block ID.
    pub fn legacy_route(&self) -> bool {
        self.block_id & 1 << 15 != 0
    }

    /// The PCI vendor ID, bits 31:16 of the block ID.
    pub fn vendor(&self) -> u16 {
        (self.block_id >> 16) as u16
    }

    /// The physical address of the registers.
    pub fn base(&self) -> u64 {
        self.base
    }

    /// The generic address structure's register width, bit offset and
    /// access size, in that order, as stored.
    pub fn address_details(&self) -> [u8; 3] {
        get(self.table.bytes(), 41)
    }

    /// The HPET's sequence number, 0 for the first block.
    pub fn number(&self) -> u8 {
        get::<1>(self.table.bytes(), 52)[0]
    }

    /// The smallest number of main counter ticks a periodic timer may be
    /// set to without losing interrupts.
    pub fn minimum_tick(&self) -> u16 {
        u16::from_le_bytes(get(self.table.bytes(), 53))
    }

    /// Bits 3:0 of the page protection byte.
    pub fn protection(&self) -> PageProtection {
        match get::<1>(self.table.bytes(), 55)[0] & 0x0F {
            0 => PageProtection::None,
            1 => PageProtection::Page4K,
            2 => PageProtection::Page64K,
            other => PageProtection::Reserved(other),
        }
    }

    /// Bits 7:4 of the page protection byte, the maker's own attributes.
    pub fn oem_attributes(&self) -> u8 {
        get::<1>(self.table.bytes(), 55)[0] >> 4
    }
}

/// `N` bytes at `at`, or zeros if they lie outside; every caller has
/// checked the length already.
fn get<const N: usize>(bytes: &[u8], at: usize) -> [u8; N] {
    bytes
        .get(at..)
        .and_then(|rest| rest.first_chunk::<N>())
        .copied()
        .unwrap_or([0; N])
}
