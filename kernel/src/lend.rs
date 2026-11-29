//! The one way the kernel keeps a record in static memory and lends it out
//! (`docs/kernel.md`, "Records that live for the whole run"). The kernel has
//! no heap, and a record that lives as long as the kernel used to sit in
//! `kernel_main`'s frame, which never returns; a large one there makes every
//! step below it deeper. A [`LendOnce`] holds such a record in a static
//! instead, and lends it exactly once, as `&'static mut`, to whoever asks
//! first; every later request gets nothing, for as long as the kernel runs.
//! Nothing gives the loan back, so the one reference is the record's only
//! way in from then on, and a record whose type is neither `Copy` nor
//! `Clone` exists once in the kernel when its value is made nowhere but in
//! its place.
//!
//! The flag is taken with an atomic swap, never waited for: a request that
//! arrives while another is being served, from a fault or a non-maskable
//! interrupt on this processor or from another processor, finds the flag
//! taken and gets nothing. The mirror's line and console in
//! `kernel/src/mirror.rs` have the same shape, but give their flag back
//! after each use.
//!
//! This file has no hardware code, so `xtask` also compiles it on the
//! development machine (with `#[path]`) and runs the tests at the bottom.

use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, Ordering};

/// A value in static memory, lent once as a mutable reference for as long
/// as the place lives (`'static` for a static). Neither `Copy` nor `Clone`.
pub struct LendOnce<T> {
    /// Set by the first [`LendOnce::take`], and never cleared.
    lent: AtomicBool,
    value: UnsafeCell<T>,
}

// SAFETY: `value` is reached only through `take`, which first sets `lent`
// with an atomic swap and makes the reference only if the swap found it
// clear. `lent` is never cleared, by `take` or anything else in this file,
// and no other method touches `value`, so in the life of the place at most
// one reference to the value is ever made, whatever runs: a fault or
// interrupt handler on this processor, or another processor, which finds
// the flag set. Sharing the place therefore never shares the value; it
// hands the value, at most once, to one user, which is moving it, so `T`
// must be `Send`. A swap is one indivisible read and write, so of all the
// swaps ever made on `lent` exactly one reads it clear, whatever the
// ordering asked for; and the value's bytes are there before any request
// (a static's since the boot stage loaded the kernel, a local's since
// before it was shared), so no ordering is needed for the one user to see
// them.
unsafe impl<T: Send> Sync for LendOnce<T> {}

impl<T> LendOnce<T> {
    /// A place holding `value`, not lent yet. In a static it is evaluated
    /// when the kernel is built: a value whose bytes are all zero costs
    /// pages of the kernel's writable segment but no bytes of its file, and
    /// any other costs its size in the file as well.
    pub const fn new(value: T) -> LendOnce<T> {
        LendOnce {
            lent: AtomicBool::new(false),
            value: UnsafeCell::new(value),
        }
    }

    /// The value, the first time it is asked for; `None` every time after.
    // A mutable reference from a shared one is what the lint warns of, a
    // second `&mut` to the same value made through another `&self`; the
    // flag is what rules that out here (see the `Sync` impl).
    #[allow(clippy::mut_from_ref)]
    pub fn take(&self) -> Option<&mut T> {
        if self.lent.swap(true, Ordering::AcqRel) {
            return None;
        }
        // SAFETY: the swap found `lent` clear and set it, so this is the
        // first and only call that gets here (see the `Sync` impl): no
        // other reference to the value exists or will be made. The value
        // was initialised by `new`, and the reference lives as long as
        // `self` is borrowed, so not past the place.
        Some(unsafe { &mut *self.value.get() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_request_gets_the_value_stored() {
        static PLACE: LendOnce<[u64; 4]> = LendOnce::new([1, 2, 3, 4]);
        let value: &'static mut [u64; 4] = PLACE.take().expect("first request");
        assert_eq!(*value, [1, 2, 3, 4]);
    }

    #[test]
    fn a_second_request_gets_nothing() {
        static PLACE: LendOnce<u64> = LendOnce::new(7);
        let first = PLACE.take().expect("first request");
        assert!(PLACE.take().is_none());
        // The first loan is untouched by the refusal, and still the value.
        assert_eq!(*first, 7);
        *first = 8;
        assert!(PLACE.take().is_none());
        assert_eq!(*first, 8);
    }

    #[test]
    fn writes_through_the_loan_reach_the_value() {
        let place = LendOnce::new(0u64);
        if let Some(value) = place.take() {
            *value = 5;
        }
        // The flag stays set: the value is never lent again, not even once
        // the loan has ended.
        assert!(place.take().is_none());
        assert_eq!(place.value.into_inner(), 5);
    }

    #[test]
    fn every_request_after_the_first_gets_nothing() {
        let place = LendOnce::new(());
        assert!(place.take().is_some());
        for _ in 0..100 {
            assert!(place.take().is_none());
        }
    }

    #[test]
    fn only_one_of_many_threads_gets_the_value() {
        static PLACE: LendOnce<u64> = LendOnce::new(3);
        let got: usize = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..16)
                .map(|_| scope.spawn(|| PLACE.take().map(|value| *value)))
                .collect();
            handles
                .into_iter()
                .filter_map(|handle| handle.join().expect("thread"))
                .inspect(|&value| assert_eq!(value, 3))
                .count()
        });
        assert_eq!(got, 1);
    }

    /// Holds that a type is neither `Copy` nor `Clone`, so that a record
    /// cannot be copied out of its loan into a second one: with either impl,
    /// both of the impls below apply and the name is ambiguous, which does
    /// not build.
    trait NotCopyOrClone<A> {
        const OK: () = ();
    }
    impl<T: ?Sized> NotCopyOrClone<()> for T {}
    struct IsCopy;
    struct IsClone;
    impl<T: Copy> NotCopyOrClone<IsCopy> for T {}
    impl<T: Clone> NotCopyOrClone<IsClone> for T {}

    #[test]
    fn the_place_and_the_records_cannot_be_copied() {
        let () = <LendOnce<u64> as NotCopyOrClone<_>>::OK;
        let () = <crate::space::DeviceArea as NotCopyOrClone<_>>::OK;
        let () = <crate::frames::TableFrames as NotCopyOrClone<_>>::OK;
        let () = <crate::found::Kept<u64> as NotCopyOrClone<_>>::OK;
    }
}
