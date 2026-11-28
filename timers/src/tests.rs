//! Tests for the library. Every layout is checked against values worked out
//! by hand from the document named at the test, with offsets and bits
//! written out here rather than taken from the library, so a failing test
//! means the library and the document disagree. The arithmetic is checked
//! against a 256-bit integer written here, which shares no code with the
//! library's 128-bit arithmetic.

// Building test data indexes and adds freely; the crate's lints are for the
// library itself.
#![allow(
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    // The wide integer's limbs read most clearly by index.
    clippy::needless_range_loop
)]

use super::*;
use hpet::{
    Capabilities, Configuration, Description, PageProtection, Timer, TimerCapabilities,
    TimerConfiguration, Trigger,
};
use pit::{Access, Channel, Command, Divisor, Mode, Status};
use tsc::{CrystalRatio, Frequencies, Registers, Vendor};

// ---- Helpers ----

/// A tiny xorshift generator (Marsaglia, 2003) so the randomised tests are
/// the same on every run without a dependency.
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, limit: u64) -> u64 {
        self.next() % limit
    }

    /// A value of a random width, 0 to 64 bits, so small and large values
    /// both turn up often.
    fn wide(&mut self) -> u64 {
        match self.below(65) {
            0 => 0,
            bits => self.next() >> (64 - bits),
        }
    }

    /// A value of a random width, 1 to 32 bits, never zero.
    fn wide_u32(&mut self) -> u32 {
        let bits = 1 + self.below(32);
        ((self.next() >> (64 - bits)) as u32).max(1)
    }

    /// A value of 1 to 64 bits, never zero.
    fn wide_nonzero(&mut self) -> u64 {
        self.wide().max(1)
    }

    fn flag(&mut self) -> bool {
        self.next() & 1 != 0
    }
}

/// A 256-bit unsigned integer, four 64-bit limbs, least significant first:
/// wide enough for every product the library forms, with room to spare.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Big([u64; 4]);

impl Big {
    const ZERO: Big = Big([0; 4]);

    fn from(value: u64) -> Big {
        Big([value, 0, 0, 0])
    }

    fn mul(self, factor: u64) -> Big {
        let mut out = [0u64; 4];
        let mut carry = 0u128;
        for i in 0..4 {
            let product = u128::from(self.0[i]) * u128::from(factor) + carry;
            out[i] = product as u64;
            carry = product >> 64;
        }
        assert_eq!(carry, 0, "the test's product does not fit in 256 bits");
        Big(out)
    }

    fn add(self, other: Big) -> Big {
        let mut out = [0u64; 4];
        let mut carry = 0u128;
        for i in 0..4 {
            let sum = u128::from(self.0[i]) + u128::from(other.0[i]) + carry;
            out[i] = sum as u64;
            carry = sum >> 64;
        }
        assert_eq!(carry, 0, "the test's sum does not fit in 256 bits");
        Big(out)
    }

    fn sub(self, other: Big) -> Big {
        let mut out = [0u64; 4];
        let mut borrow = false;
        for i in 0..4 {
            let (a, b1) = self.0[i].overflowing_sub(other.0[i]);
            let (a, b2) = a.overflowing_sub(u64::from(borrow));
            out[i] = a;
            borrow = b1 || b2;
        }
        assert!(!borrow, "the test subtracted a larger number");
        Big(out)
    }

    fn less_than(self, other: Big) -> bool {
        for i in (0..4).rev() {
            if self.0[i] != other.0[i] {
                return self.0[i] < other.0[i];
            }
        }
        false
    }

    fn bit(self, index: usize) -> bool {
        self.0[index / 64] >> (index % 64) & 1 != 0
    }

    fn shift_in(self, bit: bool) -> Big {
        assert_eq!(self.0[3] >> 63, 0);
        let mut out = [0u64; 4];
        for i in (0..4).rev() {
            out[i] = self.0[i] << 1 | if i == 0 { 0 } else { self.0[i - 1] >> 63 };
        }
        out[0] |= u64::from(bit);
        Big(out)
    }

    /// Quotient and remainder, by long division one bit at a time.
    fn divide(self, divisor: Big) -> (Big, Big) {
        assert_ne!(divisor, Big::ZERO);
        let mut quotient = Big::ZERO;
        let mut remainder = Big::ZERO;
        for index in (0..256).rev() {
            remainder = remainder.shift_in(self.bit(index));
            quotient = quotient.shift_in(false);
            if !remainder.less_than(divisor) {
                remainder = remainder.sub(divisor);
                quotient.0[0] |= 1;
            }
        }
        (quotient, remainder)
    }

    fn to_u64(self) -> Option<u64> {
        (self.0[1..] == [0, 0, 0]).then_some(self.0[0])
    }
}

/// The product of `numerator` divided by the product of `denominator`,
/// rounded as the library documents it: down, up, or to the nearest with
/// halves up. `None` when the result is above `u64::MAX`.
fn reference(numerator: &[u64], denominator: &[u64], rounding: Rounding) -> Option<u64> {
    let n = numerator.iter().fold(Big::from(1), |p, f| p.mul(*f));
    let d = denominator.iter().fold(Big::from(1), |p, f| p.mul(*f));
    let (q, r) = n.divide(d);
    let up = match rounding {
        Rounding::Down => false,
        Rounding::Up => r != Big::ZERO,
        Rounding::Nearest => !r.add(r).less_than(d),
    };
    let q = if up { q.add(Big::from(1)) } else { q };
    q.to_u64()
}

const ROUNDINGS: [Rounding; 3] = [Rounding::Down, Rounding::Up, Rounding::Nearest];

fn checked(result: Result<u64, Error>) -> Option<u64> {
    match result {
        Ok(value) => Some(value),
        Err(Error::Overflow) => None,
        Err(other) => panic!("unexpected {other:?}"),
    }
}

#[test]
fn the_reference_arithmetic_is_right_on_small_numbers() {
    // The reference is itself checked by hand: 7 / 2 is 3.5.
    assert_eq!(reference(&[7], &[2], Rounding::Down), Some(3));
    assert_eq!(reference(&[7], &[2], Rounding::Up), Some(4));
    assert_eq!(reference(&[7], &[2], Rounding::Nearest), Some(4));
    assert_eq!(reference(&[5], &[3], Rounding::Nearest), Some(2));
    assert_eq!(reference(&[4], &[3], Rounding::Nearest), Some(1));
    assert_eq!(reference(&[6], &[3], Rounding::Up), Some(2));
    // 2^64 does not fit; 2^64 - 1 does.
    assert_eq!(reference(&[1 << 32, 1 << 32], &[1], Rounding::Down), None);
    assert_eq!(
        reference(&[u64::MAX, u64::MAX], &[u64::MAX], Rounding::Up),
        Some(u64::MAX)
    );
    // (2^64 - 1)^2 / 2^64 is 2^64 - 2 and a remainder of 1.
    assert_eq!(
        reference(&[u64::MAX, u64::MAX], &[1 << 32, 1 << 32], Rounding::Down),
        Some(u64::MAX - 1)
    );
}

// ---- Rate ----

#[test]
fn a_rate_is_kept_in_lowest_terms() {
    let rate = Rate::new(1_000_000_000_000_000, 10_000_000).unwrap();
    assert_eq!((rate.ticks(), rate.seconds()), (100_000_000, 1));
    assert_eq!(rate, Rate::hz(100_000_000).unwrap());
    // 105/88 MHz is 105 000 000 ticks every 88 seconds, which reduces by
    // 8 to 13 125 000 every 11.
    assert_eq!(Rate::new(105_000_000, 88).unwrap(), pit::RATE);
    assert_eq!((pit::RATE.ticks(), pit::RATE.seconds()), (13_125_000, 11));
    let prime = Rate::new(u64::MAX, u32::MAX).unwrap();
    // 2^64 - 1 = (2^32 - 1)(2^32 + 1).
    assert_eq!((prime.ticks(), prime.seconds()), ((1 << 32) + 1, 1));
}

#[test]
fn a_zero_rate_is_refused() {
    assert_eq!(Rate::new(0, 1), Err(Error::ZeroRate));
    assert_eq!(Rate::new(1, 0), Err(Error::ZeroRate));
    assert_eq!(Rate::hz(0), Err(Error::ZeroRate));
}

#[test]
fn hertz_rounds_as_asked() {
    // 13 125 000 / 11 = 1 193 181.818...
    assert_eq!(pit::RATE.hertz(Rounding::Down), 1_193_181);
    assert_eq!(pit::RATE.hertz(Rounding::Up), 1_193_182);
    assert_eq!(pit::RATE.hertz(Rounding::Nearest), 1_193_182);
    let half = Rate::new(3, 2).unwrap();
    assert_eq!(half.hertz(Rounding::Down), 1);
    assert_eq!(half.hertz(Rounding::Nearest), 2);
    assert_eq!(Rate::hz(u64::MAX).unwrap().hertz(Rounding::Up), u64::MAX);
}

#[test]
fn conversions_worked_out_by_hand() {
    // The interval timer: 105 ticks are exactly 88 microseconds, and one
    // tick is 838.095... ns.
    let rate = pit::RATE;
    for rounding in ROUNDINGS {
        assert_eq!(rate.to_nanoseconds(105, rounding), Ok(88_000));
        assert_eq!(rate.to_ticks(88_000, rounding), Ok(105));
    }
    assert_eq!(rate.to_nanoseconds(1, Rounding::Down), Ok(838));
    assert_eq!(rate.to_nanoseconds(1, Rounding::Up), Ok(839));
    assert_eq!(rate.to_nanoseconds(1, Rounding::Nearest), Ok(838));
    // 10 ms is 11 931.8 ticks.
    assert_eq!(rate.to_ticks(10_000_000, Rounding::Down), Ok(11_931));
    assert_eq!(rate.to_ticks(10_000_000, Rounding::Up), Ok(11_932));
    assert_eq!(rate.to_ticks(10_000_000, Rounding::Nearest), Ok(11_932));

    // An HPET with a 10 ns period: 25 ns is two and a half ticks.
    let hpet = hpet::period_rate(10_000_000).unwrap();
    assert_eq!(hpet.to_nanoseconds(3, Rounding::Down), Ok(30));
    assert_eq!(hpet.to_ticks(25, Rounding::Down), Ok(2));
    assert_eq!(hpet.to_ticks(25, Rounding::Up), Ok(3));
    assert_eq!(hpet.to_ticks(25, Rounding::Nearest), Ok(3), "halves go up");
    assert_eq!(hpet.to_ticks(24, Rounding::Nearest), Ok(2));
    assert_eq!(hpet.to_ticks(0, Rounding::Up), Ok(0));

    // 1 GHz is the identity.
    let giga = Rate::hz(1_000_000_000).unwrap();
    for value in [0, 1, 12_345, u64::MAX] {
        assert_eq!(giga.to_ticks(value, Rounding::Down), Ok(value));
        assert_eq!(giga.to_nanoseconds(value, Rounding::Up), Ok(value));
    }
}

#[test]
fn conversions_at_the_largest_values_fail_instead_of_wrapping() {
    // At 3 GHz a nanosecond is 3 ticks; 2^64 - 1 is divisible by 3.
    let rate = Rate::hz(3_000_000_000).unwrap();
    let largest = u64::MAX / 3;
    assert_eq!(largest, 6_148_914_691_236_517_205, "the figure in rate.rs");
    for rounding in ROUNDINGS {
        assert_eq!(rate.to_ticks(largest, rounding), Ok(u64::MAX));
        assert_eq!(rate.to_ticks(largest + 1, rounding), Err(Error::Overflow));
        assert_eq!(rate.to_ticks(u64::MAX, rounding), Err(Error::Overflow));
    }
    // A tick is a third of a nanosecond, so every tick count converts.
    assert_eq!(rate.to_nanoseconds(u64::MAX, Rounding::Down), Ok(largest));

    // The slowest rate there is: one tick every 2^32 - 1 seconds.
    let slowest = Rate::new(1, u32::MAX).unwrap();
    assert_eq!(
        slowest.to_nanoseconds(u64::MAX, Rounding::Down),
        Err(Error::Overflow)
    );
    assert_eq!(slowest.to_nanoseconds(0, Rounding::Up), Ok(0));
    // 4 294 967 295 s is 4 294 967 295 000 000 000 ns, below 2^64.
    assert_eq!(
        slowest.to_nanoseconds(1, Rounding::Down),
        Ok(4_294_967_295_000_000_000)
    );
    assert_eq!(
        slowest.to_nanoseconds(5, Rounding::Down),
        Err(Error::Overflow)
    );
    assert_eq!(slowest.to_ticks(u64::MAX, Rounding::Down), Ok(4));
    assert_eq!(slowest.to_ticks(u64::MAX, Rounding::Up), Ok(5));

    // The fastest: 2^64 - 1 ticks a second.
    let fastest = Rate::hz(u64::MAX).unwrap();
    assert_eq!(
        fastest.to_ticks(u64::MAX, Rounding::Down),
        Err(Error::Overflow)
    );
    assert_eq!(
        fastest.to_ticks(1, Rounding::Down),
        Ok(u64::MAX / 1_000_000_000)
    );
    assert_eq!(
        fastest.to_nanoseconds(u64::MAX, Rounding::Down),
        Ok(1_000_000_000)
    );
    assert_eq!(
        fastest.to_nanoseconds(u64::MAX - 1, Rounding::Down),
        Ok(999_999_999)
    );
    assert_eq!(
        fastest.to_nanoseconds(u64::MAX - 1, Rounding::Up),
        Ok(1_000_000_000)
    );
}

#[test]
fn the_largest_input_that_converts_is_where_the_result_reaches_u64_max() {
    // For random rates, the largest nanosecond count that converts to ticks
    // rounding down is floor((2^64 * seconds * 10^9 - 1) / ticks): one more
    // gives a result of 2^64 or above.
    let mut random = Random(0x5EED_0001);
    for _ in 0..2000 {
        let rate = Rate::new(random.wide_nonzero(), random.wide_u32()).unwrap();
        let limit = Big::from(1 << 32)
            .mul(1 << 32)
            .mul(u64::from(rate.seconds()))
            .mul(1_000_000_000)
            .sub(Big::from(1))
            .divide(Big::from(rate.ticks()))
            .0;
        if let Some(largest) = limit.to_u64() {
            assert!(
                rate.to_ticks(largest, Rounding::Down).is_ok(),
                "{rate:?} at {largest}"
            );
            if let Some(next) = largest.checked_add(1) {
                assert_eq!(rate.to_ticks(next, Rounding::Down), Err(Error::Overflow));
            }
        } else {
            assert!(rate.to_ticks(u64::MAX, Rounding::Down).is_ok());
        }
        // The same for ticks to nanoseconds.
        let limit = Big::from(1 << 32)
            .mul(1 << 32)
            .mul(rate.ticks())
            .sub(Big::from(1))
            .divide(Big::from(u64::from(rate.seconds())).mul(1_000_000_000))
            .0;
        if let Some(largest) = limit.to_u64() {
            assert!(rate.to_nanoseconds(largest, Rounding::Down).is_ok());
            if let Some(next) = largest.checked_add(1) {
                assert_eq!(
                    rate.to_nanoseconds(next, Rounding::Down),
                    Err(Error::Overflow)
                );
            }
        } else {
            assert!(rate.to_nanoseconds(u64::MAX, Rounding::Down).is_ok());
        }
    }
}

#[test]
fn conversions_agree_with_wide_arithmetic_over_random_values() {
    let mut random = Random(0x5EED_0002);
    let mut overflowed = 0;
    for _ in 0..20_000 {
        let (ticks, seconds) = (random.wide_nonzero(), random.wide_u32());
        let rate = Rate::new(ticks, seconds).unwrap();
        let value = random.wide();
        for rounding in ROUNDINGS {
            // The unreduced fraction, so the reduction is checked too.
            let expected = reference(
                &[value, ticks],
                &[u64::from(seconds), 1_000_000_000],
                rounding,
            );
            assert_eq!(
                checked(rate.to_ticks(value, rounding)),
                expected,
                "{ticks}/{seconds} {value}"
            );
            let expected = reference(
                &[value, u64::from(seconds), 1_000_000_000],
                &[ticks],
                rounding,
            );
            assert_eq!(
                checked(rate.to_nanoseconds(value, rounding)),
                expected,
                "{ticks}/{seconds} {value}"
            );
            overflowed += usize::from(expected.is_none());
        }
        let expected = reference(&[ticks], &[u64::from(seconds)], Rounding::Nearest).unwrap();
        assert_eq!(rate.hertz(Rounding::Nearest), expected);
    }
    // The values reach the edge often enough for the overflow side to be
    // tested, but not so often that little else is.
    assert!((1000..20_000).contains(&overflowed), "{overflowed}");
}

#[test]
fn the_rounding_rule_holds_over_random_values() {
    // Down never exceeds the exact value, Up never falls below it, they
    // differ by one exactly when the division is inexact, and Nearest is
    // whichever is closer, Up on a tie.
    let mut random = Random(0x5EED_0003);
    for _ in 0..20_000 {
        let (ticks, seconds) = (random.wide_nonzero(), random.wide_u32());
        let rate = Rate::new(ticks, seconds).unwrap();
        let ns = random.wide() >> random.below(40);
        let (Ok(down), Ok(up), Ok(nearest)) = (
            rate.to_ticks(ns, Rounding::Down),
            rate.to_ticks(ns, Rounding::Up),
            rate.to_ticks(ns, Rounding::Nearest),
        ) else {
            continue;
        };
        // Exact value is ns * ticks / (seconds * 10^9).
        let numerator = u128::from(ns) * u128::from(ticks);
        let denominator = u128::from(seconds) * 1_000_000_000;
        let remainder = numerator % denominator;
        assert!(u128::from(down) * denominator <= numerator);
        assert_eq!(up - down, u64::from(remainder != 0));
        let expected = if 2 * remainder >= denominator {
            up
        } else {
            down
        };
        assert_eq!(nearest, expected);
    }
}

#[test]
fn a_frequency_from_a_count_over_an_interval() {
    // 30 000 000 ticks in 10 ms is 3 GHz.
    assert_eq!(
        frequency_over_nanoseconds(30_000_000, 10_000_000),
        Ok(3_000_000_000)
    );
    // 25 000 000 ticks while the interval timer counted 11 932 ticks:
    // 25e6 * 13 125 000 / (11 932 * 11) = 2 499 961 905.34..., to the
    // nearest 2 499 961 905.
    assert_eq!(frequency(25_000_000, 11_932, pit::RATE), Ok(2_499_961_905));
    // Halves go up; a third goes down.
    let hz = Rate::hz(1).unwrap();
    assert_eq!(frequency(1, 2, hz), Ok(1));
    assert_eq!(frequency(1, 3, hz), Ok(0));
    assert_eq!(frequency(0, 3, hz), Ok(0));
    assert_eq!(Rate::hz(frequency(0, 3, hz).unwrap()), Err(Error::ZeroRate));
}

#[test]
fn a_frequency_over_a_zero_interval_is_refused() {
    assert_eq!(frequency_over_nanoseconds(1, 0), Err(Error::ZeroInterval));
    assert_eq!(frequency(1, 0, pit::RATE), Err(Error::ZeroInterval));
    assert_eq!(frequency(0, 0, pit::RATE), Err(Error::ZeroInterval));
}

#[test]
fn a_frequency_too_large_is_refused() {
    let hz = Rate::hz(2).unwrap();
    assert_eq!(frequency(u64::MAX, 1, hz), Err(Error::Overflow));
    assert_eq!(frequency(u64::MAX, 2, hz), Ok(u64::MAX));
    assert_eq!(
        frequency_over_nanoseconds(u64::MAX, 1),
        Err(Error::Overflow)
    );
    assert_eq!(
        frequency_over_nanoseconds(u64::MAX, u64::MAX),
        Ok(1_000_000_000)
    );
}

#[test]
fn frequencies_agree_with_wide_arithmetic_over_random_values() {
    let mut random = Random(0x5EED_0004);
    for _ in 0..20_000 {
        let (ticks, seconds) = (random.wide_nonzero(), random.wide_u32());
        let reference_rate = Rate::new(ticks, seconds).unwrap();
        let (count, interval) = (random.wide(), random.wide_nonzero());
        let expected = reference(
            &[count, ticks],
            &[interval, u64::from(seconds)],
            Rounding::Nearest,
        );
        assert_eq!(
            checked(frequency(count, interval, reference_rate)),
            expected
        );
        let expected = reference(&[count, 1_000_000_000], &[interval], Rounding::Nearest);
        assert_eq!(
            checked(frequency_over_nanoseconds(count, interval)),
            expected
        );
    }
}

// ---- The interval timer ----

#[test]
fn the_interval_timer_ports() {
    // PC/AT platform: counters at 40h, 41h, 42h, the command at 43h, and
    // the system control port at 61h.
    assert_eq!(
        (pit::CHANNEL_0, pit::CHANNEL_1, pit::CHANNEL_2, pit::COMMAND),
        (0x40, 0x41, 0x42, 0x43)
    );
    assert_eq!(Channel::Zero.port(), 0x40);
    assert_eq!(Channel::One.port(), 0x41);
    assert_eq!(Channel::Two.port(), 0x42);
    assert_eq!(pit::SYSTEM_CONTROL, 0x61);
}

#[test]
fn command_bytes_worked_out_by_hand() {
    // 82C54 data sheet, "Control Word Format": SC1 SC0 RW1 RW0 M2 M1 M0
    // BCD, from bit 7 down.
    // 00 11 010 0: channel 0, low then high, rate generator.
    assert_eq!(Command::TIMER_INTERRUPT.encode(), 0x34);
    // 10 11 000 0: channel 2, low then high, interrupt on terminal count.
    assert_eq!(Command::CHANNEL_2_INTERVAL.encode(), 0xB0);
    let program = |channel, access, mode| Command::Program {
        channel,
        access,
        mode,
    };
    // 00 11 011 0 and 10 11 011 0: square waves.
    assert_eq!(
        program(Channel::Zero, Access::LowThenHigh, Mode::SquareWave).encode(),
        0x36
    );
    assert_eq!(
        program(Channel::Two, Access::LowThenHigh, Mode::SquareWave).encode(),
        0xB6
    );
    // 01 01 000 0 and 01 10 100 0.
    assert_eq!(
        program(Channel::One, Access::Low, Mode::InterruptOnTerminalCount).encode(),
        0x50
    );
    assert_eq!(
        program(Channel::One, Access::High, Mode::SoftwareStrobe).encode(),
        0x68
    );
    // 10 11 001 0 and 10 11 101 0.
    assert_eq!(
        program(Channel::Two, Access::LowThenHigh, Mode::OneShot).encode(),
        0xB2
    );
    assert_eq!(
        program(Channel::Two, Access::LowThenHigh, Mode::HardwareStrobe).encode(),
        0xBA
    );

    // "Counter Latch Command": SC1 SC0 then 00, bits 3:0 zero.
    assert_eq!(Command::Latch(Channel::Zero).encode(), 0x00);
    assert_eq!(Command::Latch(Channel::One).encode(), 0x40);
    assert_eq!(Command::Latch(Channel::Two).encode(), 0x80);

    // "Read-Back Command": 11, then COUNT and STATUS active low, then
    // CNT2 CNT1 CNT0, then 0.
    let read_back = |count, status, channel_0, channel_1, channel_2| Command::ReadBack {
        count,
        status,
        channel_0,
        channel_1,
        channel_2,
    };
    // 11 0 0 100 0: count and status of channel 2.
    assert_eq!(read_back(true, true, false, false, true).encode(), 0xC8);
    // 11 0 1 111 0: the counts of all three.
    assert_eq!(read_back(true, false, true, true, true).encode(), 0xDE);
    // 11 1 0 001 0: the status of channel 0.
    assert_eq!(read_back(false, true, true, false, false).encode(), 0xE2);
}

fn every_command() -> Vec<Command> {
    let channels = [Channel::Zero, Channel::One, Channel::Two];
    let accesses = [Access::Low, Access::High, Access::LowThenHigh];
    let modes = [
        Mode::InterruptOnTerminalCount,
        Mode::OneShot,
        Mode::RateGenerator,
        Mode::SquareWave,
        Mode::SoftwareStrobe,
        Mode::HardwareStrobe,
    ];
    let mut all = Vec::new();
    for channel in channels {
        all.push(Command::Latch(channel));
        for access in accesses {
            for mode in modes {
                all.push(Command::Program {
                    channel,
                    access,
                    mode,
                });
            }
        }
    }
    for bits in 0..32u8 {
        all.push(Command::ReadBack {
            count: bits & 1 != 0,
            status: bits & 2 != 0,
            channel_0: bits & 4 != 0,
            channel_1: bits & 8 != 0,
            channel_2: bits & 16 != 0,
        });
    }
    all
}

#[test]
fn every_command_decodes_to_what_was_encoded() {
    let all = every_command();
    assert_eq!(all.len(), 3 + 54 + 32);
    for command in &all {
        assert_eq!(Command::decode(command.encode()), Some(*command));
    }
    // And the decoder accepts exactly the bytes the encoder makes.
    let made: Vec<u8> = all.iter().map(|c| c.encode()).collect();
    for byte in 0..=255u8 {
        assert_eq!(
            Command::decode(byte).is_some(),
            made.contains(&byte),
            "{byte:#04x}"
        );
    }
}

#[test]
fn commands_the_library_never_makes_read_as_none() {
    // BCD counting: 00 11 010 1.
    assert_eq!(Command::decode(0x35), None);
    // The mode aliases 110 and 111: 00 11 110 0 and 00 11 111 0.
    assert_eq!(Command::decode(0x3C), None);
    assert_eq!(Command::decode(0x3E), None);
    // A read-back with its reserved bit 0 set: 11 0 0 100 1.
    assert_eq!(Command::decode(0xC9), None);
    // A latch command with bits 3:1 set: 00 00 001 0.
    assert_eq!(Command::decode(0x02), None);
}

#[test]
fn status_bytes_worked_out_by_hand() {
    // 82C54 data sheet, "Status Byte": OUTPUT, NULL COUNT, RW1 RW0, M2 M1
    // M0, BCD. 1 0 11 010 0: output high, count loaded, channel 0 as the
    // timer interrupt.
    assert_eq!(
        Status::decode(0xB4),
        Some(Status {
            output: true,
            null_count: false,
            access: Access::LowThenHigh,
            mode: Mode::RateGenerator,
            bcd: false,
        })
    );
    // 0 1 01 000 1: output low, a count waiting, low byte only, mode 0,
    // BCD.
    assert_eq!(
        Status::decode(0x51),
        Some(Status {
            output: false,
            null_count: true,
            access: Access::Low,
            mode: Mode::InterruptOnTerminalCount,
            bcd: true,
        })
    );
    // The mode aliases read as modes 2 and 3.
    assert_eq!(Status::decode(0x3C).unwrap().mode, Mode::RateGenerator);
    assert_eq!(Status::decode(0x3E).unwrap().mode, Mode::SquareWave);
    // Access bits 00 cannot be left by programming.
    assert_eq!(Status::decode(0x80), None);
}

#[test]
fn every_status_decodes_to_what_was_encoded() {
    let mut decodable = 0;
    for byte in 0..=255u8 {
        let Some(status) = Status::decode(byte) else {
            assert_eq!(byte >> 4 & 0b11, 0, "{byte:#04x}");
            continue;
        };
        decodable += 1;
        assert_eq!(Status::decode(status.encode()), Some(status));
        // The byte comes back unless its mode was an alias, which encodes
        // with bit 3 clear.
        let alias = byte >> 1 & 0b110 == 0b110;
        let expected = if alias { byte & !0b1000 } else { byte };
        assert_eq!(status.encode(), expected, "{byte:#04x}");
    }
    assert_eq!(decodable, 192);
}

#[test]
fn divisors_for_rates_worked_out_by_hand() {
    // 1 193 181.8 / 1000 = 1193.18, so 1193, which gives 13 125 000 /
    // (11 * 1193) = 1000.15 Hz.
    let divisor = Divisor::for_rate(1000).unwrap();
    assert_eq!(divisor.ticks(), 1193);
    assert_eq!(divisor.rate(), Rate::new(13_125_000, 13_123).unwrap());
    assert_eq!(divisor.rate().hertz(Rounding::Down), 1000);
    // 100 Hz: 11 931.8, so 11 932, which gives 99.998 Hz.
    let divisor = Divisor::for_rate(100).unwrap();
    assert_eq!(divisor.ticks(), 11_932);
    assert_eq!(divisor.rate().hertz(Rounding::Down), 99);
    assert_eq!(divisor.rate().hertz(Rounding::Nearest), 100);
    // The slowest rate: 19 Hz is 62 799.04; 18 Hz would need 66 287.9.
    assert_eq!(Divisor::for_rate(19).unwrap().ticks(), 62_799);
    assert_eq!(Divisor::for_rate(18), Err(Error::RateOutOfRange));
    assert_eq!(Divisor::for_rate(1), Err(Error::RateOutOfRange));
    // The fastest: 596 590 Hz is 2.000003; 596 591 Hz is 1.9999997, below
    // the smallest count, though it would round to it.
    assert_eq!(Divisor::for_rate(596_590).unwrap().ticks(), 2);
    assert_eq!(Divisor::for_rate(596_591), Err(Error::RateOutOfRange));
    assert_eq!(Divisor::for_rate(u32::MAX), Err(Error::RateOutOfRange));
    assert_eq!(Divisor::for_rate(0), Err(Error::ZeroRate));
    // The largest count's rate: 13 125 000 every 11 * 65536 seconds, 18.2
    // Hz.
    let slowest = Divisor::new(65_536).unwrap();
    assert_eq!(slowest.rate(), Rate::new(13_125_000, 720_896).unwrap());
    assert_eq!(slowest.rate().hertz(Rounding::Down), 18);
}

#[test]
fn the_divisor_chosen_is_the_nearest_count() {
    for hz in 19..=596_590u32 {
        let count = u64::from(Divisor::for_rate(hz).unwrap().ticks());
        // |13 125 000 - 11 * hz * count| <= 11 * hz / 2, with a tie going
        // to the larger count.
        let wanted = 11 * u64::from(hz);
        let product = wanted * count;
        let off = 13_125_000u64.abs_diff(product);
        assert!(2 * off <= wanted, "{hz} Hz: {count}");
        if 2 * off == wanted {
            assert!(product > 13_125_000, "{hz} Hz: a tie goes up");
        }
    }
}

#[test]
fn divisors_decode_to_what_was_encoded() {
    // A count of 65536 is written as 0, and 0 reads as 65536.
    assert_eq!(Divisor::new(65_536).unwrap().encode(), 0);
    assert_eq!(Divisor::decode(0).unwrap().ticks(), 65_536);
    assert_eq!(Divisor::new(2).unwrap().encode(), 2);
    assert_eq!(
        Divisor::new(0x1234).unwrap().encode().to_le_bytes(),
        [0x34, 0x12]
    );
    assert_eq!(Divisor::decode(1), None);
    for ticks in [0, 1, 65_537, u32::MAX] {
        assert_eq!(Divisor::new(ticks), Err(Error::CountOutOfRange));
    }
    for ticks in 2..=65_536 {
        let divisor = Divisor::new(ticks).unwrap();
        assert_eq!(Divisor::decode(divisor.encode()), Some(divisor));
    }
    for written in (0..=u16::MAX).filter(|w| *w != 1) {
        assert_eq!(Divisor::decode(written).unwrap().encode(), written);
    }
}

#[test]
fn interval_counts_for_channel_2() {
    assert_eq!(pit::interval_count(1), Ok(1));
    assert_eq!(pit::interval_count(65_536), Ok(0));
    assert_eq!(pit::interval_count(0), Err(Error::CountOutOfRange));
    assert_eq!(pit::interval_count(65_537), Err(Error::CountOutOfRange));
    for ticks in 1..=65_536 {
        let written = pit::interval_count(ticks).unwrap();
        assert_eq!(pit::interval_ticks(written), ticks);
    }
    // 10 ms is 11 931.8 ticks.
    assert_eq!(pit::interval_for(10_000_000, Rounding::Down), Ok(11_931));
    assert_eq!(pit::interval_for(10_000_000, Rounding::Nearest), Ok(11_932));
    // 65 536 ticks are 54 925 409.5 ns.
    assert_eq!(pit::interval_for(54_925_409, Rounding::Up), Ok(65_536));
    assert_eq!(pit::interval_for(54_925_410, Rounding::Down), Ok(65_536));
    assert_eq!(
        pit::interval_for(54_925_410, Rounding::Up),
        Err(Error::CountOutOfRange)
    );
    assert_eq!(
        pit::interval_for(0, Rounding::Up),
        Err(Error::CountOutOfRange)
    );
    assert_eq!(
        pit::interval_for(1, Rounding::Down),
        Err(Error::CountOutOfRange)
    );
    assert_eq!(pit::interval_for(1, Rounding::Up), Ok(1));
    assert_eq!(
        pit::interval_for(u64::MAX, Rounding::Down),
        Err(Error::CountOutOfRange)
    );
    // A latched count, low byte first.
    assert_eq!(pit::count(0x34, 0x12), 0x1234);
}

#[test]
fn the_gate_and_output_of_channel_2() {
    // NMI_SC at 61h: bit 0 the gate, bit 1 the speaker, bits 3:2 kept,
    // bits 7:4 written as zero, bit 5 the output on read.
    assert_eq!(
        (pit::GATE_2, pit::SPEAKER, pit::OUTPUT_2),
        (0x01, 0x02, 0x20)
    );
    assert_eq!(pit::gate_on(0x00), 0x01);
    assert_eq!(pit::gate_on(0xFF), 0x0D);
    assert_eq!(pit::gate_on(0x02), 0x01, "the speaker is turned off");
    assert_eq!(pit::gate_off(0xFF), 0x0C);
    assert_eq!(pit::gate_off(0x03), 0x00);
    assert!(pit::gate_is_on(pit::gate_on(0x30)));
    assert!(!pit::gate_is_on(pit::gate_off(0x31)));
    assert!(pit::output_is_high(0x20));
    assert!(pit::output_is_high(0xFF));
    assert!(!pit::output_is_high(0xDF));
}

// ---- The HPET's registers ----

#[test]
fn hpet_register_offsets() {
    // IA-PC HPET 1.0a, section 2.3, "Register Overview".
    assert_eq!(hpet::CAPABILITIES, 0x000);
    assert_eq!(hpet::CONFIGURATION, 0x010);
    assert_eq!(hpet::INTERRUPT_STATUS, 0x020);
    assert_eq!(hpet::MAIN_COUNTER, 0x0F0);
    assert_eq!(hpet::REGISTERS_SIZE, 0x400);
    let timer = |n| Timer::new(n).unwrap();
    assert_eq!(
        (
            timer(0).configuration(),
            timer(0).comparator(),
            timer(0).message_route()
        ),
        (0x100, 0x108, 0x110)
    );
    assert_eq!(
        (
            timer(2).configuration(),
            timer(2).comparator(),
            timer(2).message_route()
        ),
        (0x140, 0x148, 0x150)
    );
    assert_eq!(
        (
            timer(31).configuration(),
            timer(31).comparator(),
            timer(31).message_route()
        ),
        (0x4E0, 0x4E8, 0x4F0)
    );
    assert_eq!(timer(31).number(), 31);
    assert_eq!(Timer::new(32), Err(Error::NoSuchTimer));
    assert_eq!(Timer::new(255), Err(Error::NoSuchTimer));
}

#[test]
fn hpet_capabilities_worked_out_by_hand() {
    // "General Capabilities and ID Register": period 0x0429_B17F
    // (69 841 279 fs, 14.318 MHz) in 63:32, vendor 0x8086 in 31:16, bit 15
    // legacy routing, bit 13 a 64-bit counter, last timer 3 in 12:8,
    // revision 1.
    let value = 0x0429_B17F_8086_A301;
    let caps = Capabilities::read(value).unwrap();
    assert_eq!(
        caps,
        Capabilities {
            revision: 1,
            last_timer: 3,
            counter_64bit: true,
            legacy_route: true,
            vendor: 0x8086,
            period: 69_841_279,
        }
    );
    assert_eq!(caps.encode(), value);
    assert_eq!(caps.timers(), 4);
    assert_eq!(caps.timer(3).unwrap().number(), 3);
    assert_eq!(caps.timer(4), Err(Error::NoSuchTimer));
    // 10^15 / 69 841 279 = 14 318 179.94 Hz.
    assert_eq!(
        caps.rate(),
        Rate::new(1_000_000_000_000_000, 69_841_279).unwrap()
    );
    assert_eq!(caps.rate().hertz(Rounding::Nearest), 14_318_180);
    // A 32-bit counter, no legacy routing, 32 timers, bit 14 (reserved)
    // set and ignored.
    let caps = Capabilities::read(0x05F5_E100_1106_5F00).unwrap();
    assert_eq!(caps.last_timer, 31);
    assert_eq!(caps.timers(), 32);
    assert!(!caps.counter_64bit && !caps.legacy_route);
    assert_eq!(caps.vendor, 0x1106);
    assert_eq!(caps.encode(), 0x05F5_E100_1106_1F00);
}

#[test]
fn hpet_period_is_checked_against_the_limit() {
    // The period must be above zero and at most 0x05F5_E100 fs, 100 ns.
    assert_eq!(hpet::MAX_PERIOD, 0x05F5_E100);
    assert_eq!(
        Capabilities::read(0x0000_0000_8086_A201),
        Err(Error::ZeroPeriod)
    );
    assert!(Capabilities::read(0x05F5_E100_8086_A201).is_ok());
    assert_eq!(
        Capabilities::read(0x05F5_E101_8086_A201),
        Err(Error::PeriodTooLong)
    );
    assert_eq!(
        Capabilities::read(0xFFFF_FFFF_8086_A201),
        Err(Error::PeriodTooLong)
    );
    assert_eq!(hpet::period_rate(0), Err(Error::ZeroPeriod));
    assert_eq!(hpet::period_rate(100_000_001), Err(Error::PeriodTooLong));
    assert_eq!(hpet::period_rate(100_000_000), Rate::hz(10_000_000));
    assert_eq!(hpet::period_rate(1), Rate::hz(1_000_000_000_000_000));
}

#[test]
fn hpet_capabilities_decode_to_what_was_encoded() {
    let mut random = Random(0x5EED_0005);
    for _ in 0..10_000 {
        let value = random.next() & !(1 << 14);
        match Capabilities::read(value) {
            Ok(caps) => assert_eq!(caps.encode(), value),
            Err(error) => {
                let period = value >> 32;
                assert!(period == 0 || period > 100_000_000, "{value:#x}");
                assert!(matches!(error, Error::ZeroPeriod | Error::PeriodTooLong));
            }
        }
    }
}

#[test]
fn hpet_configuration() {
    // "General Configuration Register": bit 0 ENABLE_CNF, bit 1 LEG_RT_CNF.
    let on = Configuration {
        enabled: true,
        legacy_route: false,
    };
    assert_eq!(on.apply(0), 0b01);
    assert!(Configuration::decode(0b10).legacy_route);
    assert!(!Configuration::decode(0b10).enabled);
    // Reserved bits are written back as read.
    assert_eq!(on.apply(0xFFFF_FFFF_FFFF_FFFE), 0xFFFF_FFFF_FFFF_FFFD);
    let mut random = Random(0x5EED_0006);
    for _ in 0..1000 {
        let read = random.next();
        let wanted = Configuration {
            enabled: random.flag(),
            legacy_route: random.flag(),
        };
        let written = wanted.apply(read);
        assert_eq!(Configuration::decode(written), wanted);
        assert_eq!(written & !0b11, read & !0b11);
    }
}

#[test]
fn hpet_interrupt_status() {
    // "General Interrupt Status Register": bit N for timer N.
    let timer = |n| Timer::new(n).unwrap();
    assert_eq!(hpet::acknowledge(timer(0)), 1);
    assert_eq!(hpet::acknowledge(timer(2)), 0b100);
    assert_eq!(hpet::acknowledge(timer(31)), 0x8000_0000);
    assert!(hpet::interrupt_active(0b100, timer(2)));
    assert!(!hpet::interrupt_active(0b100, timer(1)));
    assert!(!hpet::interrupt_active(!0x8000_0000, timer(31)));
}

#[test]
fn hpet_counter_differences_wrap_with_the_counter() {
    assert_eq!(hpet::elapsed(0xFFFF_FFF0, 0x10, false), 0x20);
    assert_eq!(
        hpet::elapsed(0xFFFF_FFF0, 0x10, true),
        0xFFFF_FFFF_0000_0020
    );
    assert_eq!(hpet::elapsed(u64::MAX - 1, 1, true), 3);
    assert_eq!(hpet::elapsed(5, 5, false), 0);
    assert_eq!(hpet::elapsed(100, 250, true), 150);
}

#[test]
fn hpet_timer_registers_worked_out_by_hand() {
    // "Timer N Configuration and Capability Register": bit 4 periodic
    // capable, bit 5 64-bit capable, bit 15 message capable, 63:32 routes.
    let read = 0x00FF_0104_0000_0030;
    let can = TimerCapabilities::read(read);
    assert_eq!(
        can,
        TimerCapabilities {
            periodic: true,
            comparator_64bit: true,
            message: false,
            routes: 0x00FF_0104,
        }
    );
    assert_eq!(can.encode(), read);
    // Level, enabled, periodic, routed to input 2: bits 1, 2, 3 and 2 in
    // 13:9, 0x43E with the capability bits kept.
    let periodic = TimerConfiguration {
        trigger: Trigger::Level,
        enabled: true,
        periodic: true,
        set_value: false,
        force_32bit: false,
        route: 2,
        message: false,
    };
    assert_eq!(periodic.apply(read), Ok(0x00FF_0104_0000_043E));
    // Set value (bit 6), 32-bit mode (bit 8), route 23 (0x2E00),
    // edge, disabled, one-shot: 0x2F40, plus 0x30.
    let other = TimerConfiguration {
        trigger: Trigger::Edge,
        enabled: false,
        periodic: false,
        set_value: true,
        force_32bit: true,
        route: 23,
        message: false,
    };
    assert_eq!(other.apply(read), Ok(0x00FF_0104_0000_2F70));
    assert_eq!(TimerConfiguration::decode(0x00FF_0104_0000_2F70), other);
    // Message delivery is bit 14.
    let message = TimerConfiguration {
        message: true,
        route: 0,
        ..other
    };
    assert_eq!(message.apply(read | 1 << 15), Ok(0x00FF_0104_0000_C170));
}

#[test]
fn hpet_timer_configurations_the_timer_cannot_take_are_refused() {
    let read = 0x00FF_0104_0000_0030;
    let base = TimerConfiguration::decode(0);
    assert_eq!(base.route, 0);
    // Input 0 is not among 2, 8 and 16 to 23.
    assert_eq!(base.apply(read), Err(Error::RouteNotAllowed));
    let routed = TimerConfiguration { route: 8, ..base };
    assert!(routed.apply(read).is_ok());
    assert_eq!(
        TimerConfiguration { route: 24, ..base }.apply(read),
        Err(Error::RouteNotAllowed)
    );
    assert_eq!(
        TimerConfiguration { route: 32, ..base }.apply(u64::MAX),
        Err(Error::RouteNotAllowed)
    );
    assert_eq!(
        TimerConfiguration {
            periodic: true,
            ..routed
        }
        .apply(read & !(1 << 4)),
        Err(Error::PeriodicNotSupported)
    );
    assert_eq!(
        TimerConfiguration {
            message: true,
            ..routed
        }
        .apply(read),
        Err(Error::MessageNotSupported)
    );
}

#[test]
fn hpet_timer_configurations_decode_to_what_was_encoded() {
    let writable: u64 = 0b0100_0011_0100_1110 | 0x1F << 9;
    assert_eq!(writable, 0x7F4E);
    let mut random = Random(0x5EED_0007);
    for _ in 0..10_000 {
        // A timer that can do everything, with random reserved bits.
        let read = random.next() | 0xFFFF_FFFF_0000_0000 | 1 << 4 | 1 << 15;
        let wanted = TimerConfiguration {
            trigger: if random.flag() {
                Trigger::Level
            } else {
                Trigger::Edge
            },
            enabled: random.flag(),
            periodic: random.flag(),
            set_value: random.flag(),
            force_32bit: random.flag(),
            route: random.below(32) as u8,
            message: random.flag(),
        };
        let written = wanted.apply(read).unwrap();
        assert_eq!(TimerConfiguration::decode(written), wanted);
        assert_eq!(written & !writable, read & !writable);
    }
}

// ---- The HPET table ----

/// Sets the byte at `at` so that `bytes` sum to zero modulo 256.
fn fix_checksum(bytes: &mut [u8], at: usize) {
    bytes[at] = 0;
    let sum = bytes.iter().fold(0u8, |sum, b| sum.wrapping_add(*b));
    bytes[at] = sum.wrapping_neg();
}

/// An HPET table built from IA-PC HPET 1.0a, section 3.2.4: the 36-byte
/// ACPI header (signature at 0, length at 4, revision at 8, checksum at
/// 9), the block ID at 36, the generic address structure at 40 (space,
/// width, offset, access size, then the address at 44), the number at 52,
/// the minimum tick at 53 and the page protection at 55.
fn hpet_table(
    block_id: u32,
    space: u8,
    base: u64,
    number: u8,
    tick: u16,
    protection: u8,
) -> Vec<u8> {
    let mut t = vec![0u8; 56];
    t[0..4].copy_from_slice(b"HPET");
    t[4..8].copy_from_slice(&56u32.to_le_bytes());
    t[8] = 1;
    t[10..16].copy_from_slice(b"BISMTH");
    t[36..40].copy_from_slice(&block_id.to_le_bytes());
    t[40] = space;
    t[41] = 64;
    t[42] = 0;
    t[43] = 4;
    t[44..52].copy_from_slice(&base.to_le_bytes());
    t[52] = number;
    t[53..55].copy_from_slice(&tick.to_le_bytes());
    t[55] = protection;
    fix_checksum(&mut t, 9);
    t
}

#[test]
fn hpet_tables_worked_out_by_hand() {
    let bytes = hpet_table(0x8086_A701, 0, 0xFED0_0000, 1, 0x0080, 0x51);
    let table = Description::read(&bytes).unwrap();
    assert_eq!(table.table().bytes().len(), 56);
    assert_eq!(table.block_id(), 0x8086_A701);
    // 0xA701: revision 1, last timer 7 in bits 12:8, bit 13 set, bit 15
    // set.
    assert_eq!(table.revision(), 1);
    assert_eq!(table.last_timer(), 7);
    assert!(table.counter_64bit());
    assert!(table.legacy_route());
    assert_eq!(table.vendor(), 0x8086);
    assert_eq!(table.base(), 0xFED0_0000);
    assert_eq!(table.address_details(), [64, 0, 4]);
    assert_eq!(table.number(), 1);
    assert_eq!(table.minimum_tick(), 0x0080);
    // 0x51: protection 1 (4 KiB) in bits 3:0, OEM attributes 5 in 7:4.
    assert_eq!(table.protection(), PageProtection::Page4K);
    assert_eq!(table.oem_attributes(), 5);

    let table = hpet_table(0x1106_0200, 0, 0x1_0000_0000, 0, 0, 0x02);
    let table = Description::read(&table).unwrap();
    assert_eq!(table.last_timer(), 2);
    assert!(!table.counter_64bit() && !table.legacy_route());
    assert_eq!(table.base(), 0x1_0000_0000);
    assert_eq!(table.protection(), PageProtection::Page64K);
    for (byte, expected) in [
        (0x00, PageProtection::None),
        (0xF0, PageProtection::None),
        (0x03, PageProtection::Reserved(3)),
        (0x0F, PageProtection::Reserved(15)),
    ] {
        let bytes = hpet_table(0, 0, 0, 0, 0, byte);
        assert_eq!(Description::read(&bytes).unwrap().protection(), expected);
    }
}

#[test]
fn bad_hpet_tables_are_refused() {
    let good = hpet_table(0x8086_A201, 0, 0xFED0_0000, 0, 0, 0);
    assert!(Description::read(&good).is_ok());
    // Bytes past the length are not read.
    let mut longer = good.clone();
    longer.extend_from_slice(&[0xAA; 8]);
    assert!(Description::read(&longer).is_ok());

    // A bad checksum.
    let mut bad = good.clone();
    bad[52] ^= 1;
    assert_eq!(
        Description::read(&bad).err(),
        Some(Error::Table(bismuth_acpi::Error::BadChecksum))
    );
    // Another table.
    let mut other = good.clone();
    other[0..4].copy_from_slice(b"APIC");
    fix_checksum(&mut other, 9);
    assert_eq!(Description::read(&other).err(), Some(Error::BadSignature));
    // Too short: a stated length of 52 with a right checksum.
    let mut short = good[..52].to_vec();
    short[4..8].copy_from_slice(&52u32.to_le_bytes());
    fix_checksum(&mut short, 9);
    assert_eq!(Description::read(&short).err(), Some(Error::Truncated));
    // Just the header.
    let mut header = good[..36].to_vec();
    header[4..8].copy_from_slice(&36u32.to_le_bytes());
    fix_checksum(&mut header, 9);
    assert_eq!(Description::read(&header).err(), Some(Error::Truncated));
    // A length longer than the bytes, and fewer bytes than a header.
    assert_eq!(
        Description::read(&good[..55]).err(),
        Some(Error::Table(bismuth_acpi::Error::LengthPastEnd))
    );
    assert_eq!(
        Description::read(&good[..35]).err(),
        Some(Error::Table(bismuth_acpi::Error::Truncated))
    );
    assert_eq!(
        Description::read(&[]).err(),
        Some(Error::Table(bismuth_acpi::Error::Truncated))
    );
    // Registers in I/O space (1) or anywhere but memory (0).
    for space in [1, 2, 0x7F, 0xFF] {
        let bytes = hpet_table(0x8086_A201, space, 0xFED0_0000, 0, 0, 0);
        assert_eq!(
            Description::read(&bytes).err(),
            Some(Error::BaseNotInMemory)
        );
    }
}

#[test]
fn damaged_hpet_tables_never_panic() {
    // Any change to a byte the checksum covers is refused unless it keeps
    // the sum; whatever is accepted reads inside the bytes given.
    let good = hpet_table(0x8086_A201, 0, 0xFED0_0000, 0, 0, 0);
    let mut random = Random(0x5EED_0008);
    let mut accepted = 0;
    for _ in 0..20_000 {
        let mut bytes = good.clone();
        let len = random.below(64) as usize;
        bytes.resize(len, 0x55);
        for _ in 0..1 + random.below(4) {
            if len > 0 {
                let at = random.below(len as u64) as usize;
                bytes[at] = random.next() as u8;
            }
        }
        if random.flag() && len > 9 {
            fix_checksum(&mut bytes, 9);
        }
        if let Ok(table) = Description::read(&bytes) {
            accepted += 1;
            assert_eq!(&table.table().signature(), b"HPET");
            assert!(table.table().bytes().len() >= 56);
            assert!(table.table().bytes().len() <= bytes.len());
            let _ = (table.number(), table.minimum_tick(), table.protection());
        }
    }
    assert!(accepted > 0, "no damaged table was ever accepted");
}

/// The table QEMU generates, from the ACPI tables `bismuth-acpi` stores in
/// `acpi/tests/data/qemu-q35.bin`, captured as `acpi/tests/data/qemu-q35.md`
/// says: records of a 64-bit physical address, a 32-bit length and that
/// many bytes. The HPET table is the one at 0x0F77_7000.
fn qemu_hpet_table() -> &'static [u8] {
    let mut rest: &[u8] = include_bytes!("../../acpi/tests/data/qemu-q35.bin");
    while !rest.is_empty() {
        let address = u64::from_le_bytes(rest[0..8].try_into().unwrap());
        let length = u32::from_le_bytes(rest[8..12].try_into().unwrap()) as usize;
        let bytes = &rest[12..12 + length];
        if &bytes[0..4] == b"HPET" {
            assert_eq!(address, 0x0F77_7000);
            return bytes;
        }
        rest = &rest[12 + length..];
    }
    panic!("no HPET table in the capture");
}

#[test]
fn reads_the_hpet_table_qemu_generates() {
    let bytes = qemu_hpet_table();
    assert_eq!(bytes.len(), 56);
    let table = Description::read(bytes).unwrap();
    // Block ID 0x8086_A201: Intel's vendor ID, legacy routing, a 64-bit
    // counter, last timer 2 (three timers), revision 1.
    assert_eq!(table.block_id(), 0x8086_A201);
    assert_eq!(table.vendor(), 0x8086);
    assert!(table.legacy_route());
    assert!(table.counter_64bit());
    assert_eq!(table.last_timer(), 2);
    assert_eq!(table.revision(), 1);
    // In memory at FED0_0000h, the generic address structure's width,
    // offset and access size left at zero.
    assert_eq!(table.base(), 0xFED0_0000);
    assert_eq!(table.address_details(), [0, 0, 0]);
    assert_eq!(table.number(), 0);
    assert_eq!(table.minimum_tick(), 0);
    assert_eq!(table.protection(), PageProtection::None);
    assert_eq!(table.oem_attributes(), 0);
}

// ---- The HPET's registers as QEMU presents them ----

fn qemu_registers() -> &'static [u8; 1024] {
    include_bytes!("../tests/data/qemu-hpet-registers.bin")
}

fn register(at: usize) -> u64 {
    u64::from_le_bytes(qemu_registers()[at..at + 8].try_into().unwrap())
}

#[test]
fn reads_the_registers_of_qemus_hpet() {
    // The 1024 bytes at FED0_0000h, captured as
    // `tests/data/qemu-hpet-registers.md` says, before anything had turned
    // the counter on.
    // Capabilities 0x0098_9680_8086_A201: a period of 0x98_9680 fs, which
    // is 10 ns, 100 MHz, inside the limit; the low half matches the
    // table's block ID.
    let value = register(hpet::CAPABILITIES);
    assert_eq!(value, 0x0098_9680_8086_A201);
    let caps = Capabilities::read(value).unwrap();
    assert_eq!(
        caps,
        Capabilities {
            revision: 1,
            last_timer: 2,
            counter_64bit: true,
            legacy_route: true,
            vendor: 0x8086,
            period: 10_000_000,
        }
    );
    assert_eq!(
        value as u32,
        Description::read(qemu_hpet_table()).unwrap().block_id()
    );
    assert_eq!(caps.rate(), Rate::hz(100_000_000).unwrap());
    assert_eq!(caps.timers(), 3);
    // Not enabled, nothing pending, the counter still at zero.
    assert_eq!(register(hpet::CONFIGURATION), 0);
    assert_eq!(
        Configuration::decode(register(hpet::CONFIGURATION)),
        Configuration {
            enabled: false,
            legacy_route: false
        }
    );
    assert_eq!(register(hpet::INTERRUPT_STATUS), 0);
    assert_eq!(register(hpet::MAIN_COUNTER), 0);
    // Each of the three timers: 0x00FF_0104_0000_0030, periodic and
    // 64-bit capable, no message delivery, routable to I/O APIC inputs 2,
    // 8 and 16 to 23 (QEMU's `hpet-intcap` 0xFF0104); configured as after
    // reset; comparator all ones; message route zero.
    for number in 0..3 {
        let timer = caps.timer(number).unwrap();
        let value = register(timer.configuration());
        assert_eq!(value, 0x00FF_0104_0000_0030, "timer {number}");
        assert_eq!(
            TimerCapabilities::read(value),
            TimerCapabilities {
                periodic: true,
                comparator_64bit: true,
                message: false,
                routes: 0x00FF_0104,
            }
        );
        assert_eq!(
            TimerConfiguration::decode(value),
            TimerConfiguration {
                trigger: Trigger::Edge,
                enabled: false,
                periodic: false,
                set_value: false,
                force_32bit: false,
                route: 0,
                message: false,
            }
        );
        assert_eq!(register(timer.comparator()), u64::MAX);
        assert_eq!(register(timer.message_route()), 0);
    }
    // The registers of timers 3 to 31 and everything else read as zero.
    let all = qemu_registers();
    for (at, byte) in all.iter().enumerate() {
        let known = (0..8).contains(&at)
            || (0..3).any(|n| {
                let base = 0x100 + 0x20 * n;
                (base..base + 16).contains(&at)
            });
        if !known {
            assert_eq!(*byte, 0, "byte {at:#x}");
        }
    }
    // Programming timer 0 to interrupt periodically on input 2 keeps the
    // capability bits as QEMU shows them.
    let periodic = TimerConfiguration {
        trigger: Trigger::Edge,
        enabled: true,
        periodic: true,
        set_value: true,
        force_32bit: false,
        route: 2,
        message: false,
    };
    let timer_0 = register(caps.timer(0).unwrap().configuration());
    assert_eq!(periodic.apply(timer_0), Ok(0x00FF_0104_0000_047C));
}

// ---- The time-stamp counter ----

/// Leaf 0 with `max` as the highest basic leaf and a 12-character vendor
/// string in EBX, EDX, ECX.
fn leaf_0(max: u32, vendor: &[u8; 12]) -> Registers {
    let part = |at: usize| u32::from_le_bytes(vendor[at..at + 4].try_into().unwrap());
    Registers {
        eax: max,
        ebx: part(0),
        edx: part(4),
        ecx: part(8),
    }
}

#[test]
fn vendors_worked_out_by_hand() {
    // "Genu" "ineI" "ntel" and "Auth" "enti" "cAMD", little-endian.
    let intel = Registers {
        eax: 0x16,
        ebx: 0x756E_6547,
        edx: 0x4965_6E69,
        ecx: 0x6C65_746E,
    };
    let amd = Registers {
        eax: 0x10,
        ebx: 0x6874_7541,
        edx: 0x6974_6E65,
        ecx: 0x444D_4163,
    };
    assert_eq!(Vendor::decode(intel), Vendor::Intel);
    assert_eq!(Vendor::decode(amd), Vendor::Amd);
    assert_eq!(leaf_0(0x16, b"GenuineIntel"), intel);
    assert_eq!(leaf_0(0x10, b"AuthenticAMD"), amd);
    // The registers in the wrong order are not Intel's string.
    let swapped = Registers {
        edx: intel.ecx,
        ecx: intel.edx,
        ..intel
    };
    assert_eq!(Vendor::decode(swapped), Vendor::Other);
    assert_eq!(Vendor::decode(leaf_0(1, b"KVMKVMKVM\0\0\0")), Vendor::Other);
    assert_eq!(Vendor::decode(Registers::default()), Vendor::Other);
}

#[test]
fn whether_there_is_a_counter() {
    // Leaf 1, EDX bit 4, for every vendor.
    let leaf_1 = Registers {
        edx: 1 << 4,
        ..Registers::default()
    };
    for vendor in [b"GenuineIntel", b"AuthenticAMD", b"HygonGenuine"] {
        assert!(tsc::present(leaf_0(1, vendor), leaf_1));
        assert!(!tsc::present(leaf_0(0, vendor), leaf_1), "no leaf 1");
    }
    let without = Registers {
        edx: !(1 << 4),
        ..Registers::default()
    };
    assert!(!tsc::present(leaf_0(1, b"GenuineIntel"), without));
}

#[test]
fn whether_the_counter_is_invariant() {
    // Leaf 8000_0007h, EDX bit 8, for every vendor, if leaf 8000_0000h's
    // EAX reaches it.
    let max = |eax| Registers {
        eax,
        ..Registers::default()
    };
    let leaf = |edx| Registers {
        edx,
        ..Registers::default()
    };
    assert!(tsc::invariant(max(0x8000_0008), leaf(0x100)));
    assert!(tsc::invariant(max(0x8000_0007), leaf(0x100)));
    assert!(!tsc::invariant(max(0x8000_0006), leaf(0x100)));
    assert!(!tsc::invariant(max(0), leaf(0x100)));
    assert!(!tsc::invariant(max(0x8000_0008), leaf(!0x100)));
}

#[test]
fn the_rate_from_leaf_15h() {
    let intel = leaf_0(0x16, b"GenuineIntel");
    // A 38.4 MHz crystal and a ratio of 156/2: 2 995 200 000 Hz.
    let leaf_15 = Registers {
        eax: 2,
        ebx: 156,
        ecx: 38_400_000,
        edx: 0,
    };
    let ratio = tsc::crystal_ratio(intel, leaf_15).unwrap();
    assert_eq!(
        ratio,
        CrystalRatio {
            numerator: 156,
            denominator: 2,
            crystal_hz: Some(38_400_000),
        }
    );
    assert_eq!(ratio.rate(), Some(Rate::hz(2_995_200_000).unwrap()));
    assert_eq!(
        tsc::stated_rate(intel, leaf_15),
        Rate::hz(2_995_200_000).ok()
    );
    // A 24 MHz crystal and a ratio of 125/3: 1 000 000 000 Hz exactly.
    // With 100/7 the rate is not a whole number of hertz and is kept as
    // 2 400 000 000 ticks every 7 seconds.
    let leaf = |eax, ebx, ecx| Registers {
        eax,
        ebx,
        ecx,
        edx: 0,
    };
    assert_eq!(
        tsc::stated_rate(intel, leaf(3, 125, 24_000_000)),
        Rate::hz(1_000_000_000).ok()
    );
    let odd = tsc::stated_rate(intel, leaf(7, 100, 24_000_000)).unwrap();
    assert_eq!((odd.ticks(), odd.seconds()), (2_400_000_000, 7));
    // The largest values fit: (2^32 - 1)^2 ticks a second.
    let largest = tsc::stated_rate(intel, leaf(1, u32::MAX, u32::MAX)).unwrap();
    assert_eq!(largest.ticks(), u64::from(u32::MAX) * u64::from(u32::MAX));
    // No crystal stated: the ratio, but no rate.
    let ratio = tsc::crystal_ratio(intel, leaf(2, 176, 0)).unwrap();
    assert_eq!(ratio.crystal_hz, None);
    assert_eq!(ratio.rate(), None);
    assert_eq!(tsc::stated_rate(intel, leaf(2, 176, 0)), None);
    // No ratio stated.
    assert_eq!(tsc::crystal_ratio(intel, leaf(0, 176, 24_000_000)), None);
    assert_eq!(tsc::crystal_ratio(intel, leaf(2, 0, 24_000_000)), None);
    // Leaf 15h not there, or not Intel's.
    assert_eq!(
        tsc::crystal_ratio(leaf_0(0x14, b"GenuineIntel"), leaf_15),
        None
    );
    assert!(tsc::crystal_ratio(leaf_0(0x15, b"GenuineIntel"), leaf_15).is_some());
    assert_eq!(
        tsc::crystal_ratio(leaf_0(0x16, b"AuthenticAMD"), leaf_15),
        None
    );
    assert_eq!(
        tsc::stated_rate(leaf_0(0x16, b"AuthenticAMD"), leaf_15),
        None
    );
}

#[test]
fn the_frequencies_from_leaf_16h() {
    let intel = leaf_0(0x16, b"GenuineIntel");
    // 3000, 4200 and 100 MHz in bits 15:0; bits 31:16 reserved and
    // ignored.
    let leaf_16 = Registers {
        eax: 0xFFFF_0BB8,
        ebx: 0x0000_1068,
        ecx: 0x0000_0064,
        edx: 0xFFFF_FFFF,
    };
    assert_eq!(
        tsc::frequencies(intel, leaf_16),
        Some(Frequencies {
            base_mhz: Some(3000),
            max_mhz: Some(4200),
            bus_mhz: Some(100),
        })
    );
    let only_base = Registers {
        eax: 2100,
        ..Registers::default()
    };
    assert_eq!(
        tsc::frequencies(intel, only_base),
        Some(Frequencies {
            base_mhz: Some(2100),
            max_mhz: None,
            bus_mhz: None,
        })
    );
    // Nothing stated, or the reserved bits only.
    assert_eq!(tsc::frequencies(intel, Registers::default()), None);
    let reserved = Registers {
        eax: 0xFFFF_0000,
        ebx: 0xFFFF_0000,
        ecx: 0xFFFF_0000,
        edx: 0,
    };
    assert_eq!(tsc::frequencies(intel, reserved), None);
    // Leaf 16h not there, or not Intel's.
    assert_eq!(
        tsc::frequencies(leaf_0(0x15, b"GenuineIntel"), leaf_16),
        None
    );
    assert_eq!(
        tsc::frequencies(leaf_0(0x16, b"AuthenticAMD"), leaf_16),
        None
    );
}
