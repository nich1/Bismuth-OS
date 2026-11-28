//! A clock's rate and the arithmetic on it.
//!
//! A rate is kept as a fraction, `ticks` ticks every `seconds` seconds, so
//! every clock here is held exactly: the interval timer's 105/88 MHz is
//! 13 125 000 ticks every 11 seconds, an HPET with a period of `p`
//! femtoseconds is 10^15 ticks every `p` seconds, and a time-stamp counter
//! stated as a crystal times a ratio is `crystal * numerator` ticks every
//! `denominator` seconds.
//!
//! # Rounding and range
//!
//! Every conversion computes the exact rational result in 128-bit integers
//! and then rounds it once, as the caller's [`Rounding`] says: down (toward
//! zero), up (away from zero), or to the nearest integer with halves going
//! up. The products involved are at most `(2^64 - 1)^2` and
//! `(2^64 - 1) * (2^32 - 1) * 10^9`, both below 2^128, so no step can
//! overflow and every result that is returned is exact for every input. A
//! result above `u64::MAX` is never wrapped or saturated: the conversion
//! returns [`Error::Overflow`]. The largest input that converts is therefore
//! the largest one whose rounded result is at most `u64::MAX`; for example,
//! at 3 GHz [`Rate::to_ticks`] accepts every nanosecond count up to
//! 6 148 914 691 236 517 205 when rounding down (about 195 years), and
//! [`Rate::to_nanoseconds`] accepts every tick count, since a tick is
//! shorter than a nanosecond.

use crate::Error;

const NANOSECONDS_PER_SECOND: u128 = 1_000_000_000;

/// How a conversion rounds a result that is not a whole number.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rounding {
    /// Toward zero: the largest whole number not above the exact value.
    Down,
    /// Away from zero: the smallest whole number not below the exact value.
    /// A wait converted this way is never shorter than asked.
    Up,
    /// To the nearest whole number; exactly half way rounds up.
    Nearest,
}

/// A clock's rate: `ticks` ticks every `seconds` seconds, both above zero,
/// kept in lowest terms so that equal rates compare equal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rate {
    ticks: u64,
    seconds: u32,
}

impl Rate {
    /// `ticks` ticks every `seconds` seconds, reduced to lowest terms.
    pub fn new(ticks: u64, seconds: u32) -> Result<Rate, Error> {
        if ticks == 0 || seconds == 0 {
            return Err(Error::ZeroRate);
        }
        let common = gcd(ticks, u64::from(seconds));
        Ok(Rate {
            ticks: ticks.checked_div(common).unwrap_or(ticks),
            seconds: u64::from(seconds)
                .checked_div(common)
                .and_then(|s| u32::try_from(s).ok())
                .unwrap_or(seconds),
        })
    }

    /// A rate of `hz` ticks a second.
    pub fn hz(hz: u64) -> Result<Rate, Error> {
        Rate::new(hz, 1)
    }

    /// A rate given in lowest terms already, for constants.
    pub(crate) const fn reduced(ticks: u64, seconds: u32) -> Rate {
        Rate { ticks, seconds }
    }

    /// The ticks in [`Rate::seconds`] seconds.
    pub fn ticks(self) -> u64 {
        self.ticks
    }

    /// The seconds [`Rate::ticks`] ticks take.
    pub fn seconds(self) -> u32 {
        self.seconds
    }

    /// The rate in whole ticks a second, rounded as asked. Never overflows:
    /// it is at most `ticks`.
    pub fn hertz(self, rounding: Rounding) -> u64 {
        divide(u128::from(self.ticks), u128::from(self.seconds), rounding).unwrap_or(u64::MAX)
    }

    /// How many nanoseconds `ticks` ticks take, rounded as asked:
    /// `ticks * seconds * 10^9 / self.ticks`. Fails with
    /// [`Error::Overflow`] when the rounded result is above `u64::MAX`.
    pub fn to_nanoseconds(self, ticks: u64, rounding: Rounding) -> Result<u64, Error> {
        let numerator = u128::from(ticks)
            .checked_mul(u128::from(self.seconds))
            .and_then(|n| n.checked_mul(NANOSECONDS_PER_SECOND))
            .ok_or(Error::Overflow)?;
        divide(numerator, u128::from(self.ticks), rounding)
    }

    /// How many ticks `nanoseconds` nanoseconds take, rounded as asked:
    /// `nanoseconds * self.ticks / (seconds * 10^9)`. Fails with
    /// [`Error::Overflow`] when the rounded result is above `u64::MAX`.
    pub fn to_ticks(self, nanoseconds: u64, rounding: Rounding) -> Result<u64, Error> {
        let numerator = u128::from(nanoseconds)
            .checked_mul(u128::from(self.ticks))
            .ok_or(Error::Overflow)?;
        let denominator = u128::from(self.seconds)
            .checked_mul(NANOSECONDS_PER_SECOND)
            .ok_or(Error::Overflow)?;
        divide(numerator, denominator, rounding)
    }
}

/// The rate, in ticks a second rounded to the nearest (halves up), of a
/// clock that counted `count` ticks while a `reference` clock counted
/// `reference_ticks`: `count * reference.ticks / (reference_ticks *
/// reference.seconds)`. A count of zero gives 0, which [`Rate::hz`] then
/// refuses. Fails with [`Error::ZeroInterval`] when `reference_ticks` is
/// zero and [`Error::Overflow`] when the result is above `u64::MAX`.
pub fn frequency(count: u64, reference_ticks: u64, reference: Rate) -> Result<u64, Error> {
    // `reference.seconds` is never zero, so the denominator is zero exactly
    // when `reference_ticks` is, and `divide` then gives ZeroInterval.
    let numerator = u128::from(count)
        .checked_mul(u128::from(reference.ticks))
        .ok_or(Error::Overflow)?;
    let denominator = u128::from(reference_ticks)
        .checked_mul(u128::from(reference.seconds))
        .ok_or(Error::Overflow)?;
    divide(numerator, denominator, Rounding::Nearest)
}

/// [`frequency`] over an interval measured in nanoseconds: `count * 10^9 /
/// nanoseconds`, rounded to the nearest, halves up.
pub fn frequency_over_nanoseconds(count: u64, nanoseconds: u64) -> Result<u64, Error> {
    frequency(count, nanoseconds, Rate::reduced(1_000_000_000, 1))
}

/// `numerator / denominator`, rounded as asked, if it fits in 64 bits. A
/// zero denominator gives [`Error::ZeroInterval`]: only [`frequency`]
/// passes one, for a zero interval.
pub(crate) fn divide(numerator: u128, denominator: u128, rounding: Rounding) -> Result<u64, Error> {
    let quotient = numerator
        .checked_div(denominator)
        .ok_or(Error::ZeroInterval)?;
    let remainder = numerator
        .checked_rem(denominator)
        .ok_or(Error::ZeroInterval)?;
    let up = match rounding {
        Rounding::Down => false,
        Rounding::Up => remainder != 0,
        // `remainder >= denominator - remainder` is `2 * remainder >=
        // denominator` without the doubling, which could overflow.
        Rounding::Nearest => remainder >= denominator.wrapping_sub(remainder),
    };
    // The quotient is at most u128::MAX / 1, and when it is that the
    // remainder is zero, so adding one cannot overflow; checked anyway.
    let rounded = if up {
        quotient.checked_add(1).ok_or(Error::Overflow)?
    } else {
        quotient
    };
    u64::try_from(rounded).map_err(|_| Error::Overflow)
}

/// The greatest common divisor, by Euclid's algorithm. `gcd(a, 0)` is `a`.
fn gcd(mut a: u64, mut b: u64) -> u64 {
    while let Some(r) = a.checked_rem(b) {
        a = b;
        b = r;
    }
    a
}
