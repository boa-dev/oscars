//! What a panic during a collection does.
//!
//! A collection runs user code of two kinds. Finalizers and `Drop` run on a
//! consistent heap: under `std` each runs inside `catch_unwind`, the
//! collection completes, and then the first panic is resumed
//! ([`DeferredPanic`]). Everything else (marking, `Trace::trace`,
//! `Trace::relocate`, the collector's own bookkeeping) runs while marks,
//! pins and the remembered set are half-updated; a panic there would leave
//! the next collection freeing reachable objects, so it aborts the process
//! instead ([`AbortOnUnwind`]). Without `std` nothing can be caught, so
//! every panic during a collection aborts. The exception is a failed check
//! of `verify_heap` after marking: it reports a heap already broken, and
//! unwinds so a test can expect it.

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

/// The first panic out of a finalizer or `Drop` during one collection or
/// teardown, held until the heap is consistent again. Without `std` it
/// catches nothing: a panic unwinds into the [`AbortOnUnwind`] guard.
#[must_use = "a deferred panic must be resumed"]
#[derive(Default)]
pub(crate) struct DeferredPanic {
    #[cfg(feature = "std")]
    payload: Option<rust_alloc::boxed::Box<dyn core::any::Any + Send>>,
}

impl DeferredPanic {
    /// Runs `f` on each of `items`. One that panics is skipped; the rest
    /// still run. A single `catch_unwind` covers the whole run until a
    /// panic.
    #[inline]
    pub(crate) fn for_each<T>(&mut self, items: &[T], mut f: impl FnMut(&T)) {
        let mut next = 0;
        while next < items.len() {
            self.catch(|| {
                while let Some(item) = items.get(next) {
                    next += 1;
                    f(item);
                }
            });
        }
    }

    /// Runs `f`, keeping its panic if it is the first.
    #[inline]
    pub(crate) fn catch(&mut self, f: impl FnOnce()) {
        #[cfg(feature = "std")]
        if let Err(payload) = std::panic::catch_unwind(core::panic::AssertUnwindSafe(f)) {
            self.payload.get_or_insert(payload);
        }
        #[cfg(not(feature = "std"))]
        f();
    }

    /// Resumes the caught panic, if any. Dropped instead while the thread
    /// is already unwinding, where a second panic would abort.
    pub(crate) fn resume(self) {
        #[cfg(feature = "std")]
        if let Some(payload) = self.payload
            && !std::thread::panicking()
        {
            std::panic::resume_unwind(payload);
        }
    }
}
