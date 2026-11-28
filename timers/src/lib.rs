//! The values a kernel writes to and reads from the clocks it can measure
//! the processor's own timer against, and the arithmetic every choice of
//! clock needs:
//!
//! - [`pit`]: the legacy interval timer, the 8254, with its ports, command
//!   bytes, divisors and the channel 2 gate and output bits;
//! - [`hpet`]: the high precision event timer, with its ACPI table and its
//!   registers;
//! - [`tsc`]: what the processor reports about its time-stamp counter,
//!   decoded from `CPUID` register values the caller read;
//! - [`Rate`]: a clock's rate, conversions between its ticks and
//!   nanoseconds, and [`frequency`], a rate measured against another clock.
//!
//! Nothing here touches the hardware or executes `CPUID`. Builders check
//! their input and return an [`Error`]; readers of registers take any
//! value, and several accept values this library would never write: each
//! one's documentation says what it refuses. Nothing allocates. Nothing is
//! meant to panic: the lints below forbid indexing, unchecked arithmetic
//! and unwrapping, and the tests cover the shifts by a variable amount,
//! which the lints do not see.
//! The local APIC's timer is in `bismuth-apic`, not here.

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]
#![deny(
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unreachable,
    clippy::todo,
    clippy::unimplemented,
    clippy::panic_in_result_fn,
    clippy::unwrap_in_result,
    clippy::string_slice,
    clippy::fallible_impl_from
)]
// No lint covers `assert!` outside a function returning `Result`,
// `split_at`, `copy_from_slice`, `chunks` or `windows`; the library uses
// none of them.

#[cfg(test)]
mod tests;

pub mod hpet;
pub mod pit;
mod rate;
pub mod tsc;

pub use rate::{Rate, Rounding, frequency, frequency_over_nanoseconds};

/// Why a value was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// A rate of zero: zero ticks, zero seconds, or a wanted rate of 0 Hz.
    ZeroRate,
    /// A rate the interval timer cannot produce: it needs a count from 2
    /// to 65536.
    RateOutOfRange,
    /// An interval timer count outside what its mode allows.
    CountOutOfRange,
    /// An HPET counter period of zero.
    ZeroPeriod,
    /// An HPET counter period above 100 ns, the specification's limit.
    PeriodTooLong,
    /// An HPET timer number past the last timer.
    NoSuchTimer,
    /// An HPET timer asked to run periodically when it cannot.
    PeriodicNotSupported,
    /// An HPET timer routed to an I/O APIC input it cannot reach.
    RouteNotAllowed,
    /// An HPET timer asked to deliver its interrupt as a message when it
    /// cannot.
    MessageNotSupported,
    /// The ACPI table under the HPET table failed its own checks.
    Table(bismuth_acpi::Error),
    /// The table is not an HPET table.
    BadSignature,
    /// The HPET table is shorter than its 56 bytes.
    Truncated,
    /// The HPET table puts the registers somewhere other than memory.
    BaseNotInMemory,
    /// A measurement over an interval of zero.
    ZeroInterval,
    /// The result does not fit in 64 bits.
    Overflow,
}
