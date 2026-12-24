//! What a panic during a collection does.
//!
//! A collection runs user code (`Trace::trace`, `Drop`) between its own
//! bookkeeping, while marks are half-updated and dead objects half
//! destroyed; a panic there would leave the next collection freeing
//! reachable objects, so it aborts the process instead ([`AbortOnUnwind`]).
//! The exception is a failed check of `verify_heap` after marking: it
//! reports a heap already broken, and unwinds so a test can expect it.

/// Aborts the process if a panic unwinds past it: dropping it while
/// unwinding panics again, and a panic during unwinding aborts. Disarmed by
/// [`disarm`](Self::disarm) on the normal path.
#[must_use]
pub(crate) struct AbortOnUnwind(());

impl AbortOnUnwind {
    #[inline]
    pub(crate) fn arm() -> Self {
        Self(())
    }

    #[inline]
    pub(crate) fn disarm(self) {
        core::mem::forget(self);
    }
}

impl Drop for AbortOnUnwind {
    fn drop(&mut self) {
        panic!("oscars: a panic unwound out of a collection's own phases; aborting");
    }
}
