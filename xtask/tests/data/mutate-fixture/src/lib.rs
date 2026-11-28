//! The crate `cargo xtask mutate`'s own end-to-end test mutates. Each
//! change the command makes here has a known end, which the test in
//! `xtask/src/mutate/tests.rs` expects.

/// How many items [`zeros`] returns. Any other number does not build.
const N: usize = 2;

/// Whether `a` is below `b`. A test notices `<=`.
pub fn below(a: u32, b: u32) -> bool {
    a < b
}

/// The larger of two numbers. `>=` gives the same answer, so no test can
/// notice it.
pub fn larger(a: u32, b: u32) -> u32 {
    if a > b { a } else { b }
}

/// Returns once `ready`. Without the `!` it never returns when ready.
pub fn wait(ready: bool) {
    while !ready {}
}

/// `N` zeros. A test notices a one.
pub fn zeros() -> [u8; N] {
    [0, 0]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn below_is_strict() {
        assert!(below(1, 2));
        assert!(!below(2, 2));
    }

    #[test]
    fn larger_picks_the_larger() {
        assert_eq!(larger(1, 2), 2);
        assert_eq!(larger(3, 2), 3);
    }

    #[test]
    fn wait_returns_when_ready() {
        wait(true);
    }

    #[test]
    fn zeros_are_zero() {
        assert_eq!(zeros(), [0, 0]);
    }
}
