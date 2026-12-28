//! [`DetachedContext`]: a heap with one mutation window open for its whole
//! life.

use core::mem::MaybeUninit;
use core::ptr::{NonNull, addr_of, addr_of_mut};

use rust_alloc::boxed::Box;

use super::{GcConfig, GcContext, MutationContext, Trace, Tracer};

/// A heap and one mutation window held open for the heap's whole life.
///
/// For an embedder that cannot close windows, such as an interpreter whose
/// values hold `Gc<'static, _>` handles: it allocates through
/// [`mc`](Self::mc) and collects only at its own safepoints, through
/// [`collect_at_safepoint`](Self::collect_at_safepoint) or
/// [`collect_at_safepoint_compacting`](Self::collect_at_safepoint_compacting),
/// tracing the handles it holds.
///
/// Dropping it destroys the heap, unless a [`RootPin`](super::RootPin) is
/// alive: the embedder then still holds a borrow into a pinned object, and
/// the heap is leaked instead.
pub struct DetachedContext {
    /// From `Box::into_raw`, and freed in `Drop`. The window borrows from
    /// the heap beside it; keeping those borrows behind a raw pointer keeps
    /// them out of every call this value is moved into.
    inner: NonNull<Detached>,
}

/// The heap and the window borrowing from it.
struct Detached {
    heap: GcContext,
    mc: MutationContext<'static>,
}

impl DetachedContext {
    /// Moves `heap` into a box and opens the window. For a heap set up
    /// first, through `&mut GcContext`; see [`with_config`](Self::with_config).
    ///
    /// # Safety
    ///
    /// - No handle of the window (a copy of [`mc`](Self::mc), a `Gc`, a
    ///   borrow through one) may be used after this context is dropped,
    ///   unless a [`RootPin`](super::RootPin) on its object was alive when
    ///   it dropped. No `Gc` or `MutationContext` of the window may outlive
    ///   the context.
    /// - Handles never cross heaps. Every detached window has the brand
    ///   `'static`, so the compiler cannot tell two apart: a `Gc` of one
    ///   context must not be stored in, or passed to a window of, another.
    ///   The handles that carry their context's id (`Weak`, roots,
    ///   `TracedRef`) and the window's `root`, `downgrade` and
    ///   `traced_ref` panic on a foreign object, but storing a `Gc` into
    ///   another heap's object is not checked.
    #[must_use]
    pub unsafe fn new(heap: GcContext) -> Self {
        let inner = Box::into_raw(Box::new(MaybeUninit::<Detached>::uninit())).cast::<Detached>();
        // SAFETY: `inner` is a fresh allocation for a `Detached`; the heap is
        // written before the window borrows it, and the window last. The
        // heap never moves, `Drop` frees it only when no pinned borrow is
        // left, and the caller's contract keeps every other handle of the
        // window inside this context's life.
        unsafe {
            addr_of_mut!((*inner).heap).write(heap);
            let mc = (*addr_of!((*inner).heap)).mutate(|mc| mc.detach());
            addr_of_mut!((*inner).mc).write(mc);
            Self {
                inner: NonNull::new_unchecked(inner),
            }
        }
    }

    /// A heap built as `config` says ([`GcContext::with_config`]), with
    /// its window open.
    ///
    /// # Safety
    ///
    /// As [`new`](Self::new).
    #[must_use]
    pub unsafe fn with_config(config: GcConfig) -> Self {
        // SAFETY: the caller's contract.
        unsafe { Self::new(GcContext::with_config(config)) }
    }

    /// The window. Copies of it are handles under [`new`](Self::new)'s
    /// contract.
    #[inline]
    #[must_use]
    pub fn mc(&self) -> &MutationContext<'static> {
        // SAFETY: initialised in `new`, owned until `Drop`, only shared.
        unsafe { &(*self.inner.as_ptr()).mc }
    }

    /// The heap: its statistics, collection requests and ids.
    #[inline]
    #[must_use]
    pub fn heap(&self) -> &GcContext {
        // SAFETY: as in `mc`.
        unsafe { &(*self.inner.as_ptr()).heap }
    }

    /// [`GcContext::collect_at_safepoint`] on the heap.
    ///
    /// # Safety
    ///
    /// As [`GcContext::collect_at_safepoint`]: every handle of the window
    /// that is live at the call is reachable from the root table or
    /// `trace_roots`.
    pub unsafe fn collect_at_safepoint<F>(&self, trace_roots: F)
    where
        F: FnOnce(&mut Tracer<'_>),
    {
        // SAFETY: the caller's contract.
        unsafe { self.heap().collect_at_safepoint(trace_roots) }
    }

    /// [`GcContext::collect_at_safepoint_compacting`] on the heap.
    ///
    /// # Safety
    ///
    /// As [`GcContext::collect_at_safepoint_compacting`].
    pub unsafe fn collect_at_safepoint_compacting<R, P>(&self, roots: &mut R, pinned: P)
    where
        R: Trace + ?Sized,
        P: FnOnce(&mut Tracer<'_>),
    {
        // SAFETY: the caller's contract.
        unsafe { self.heap().collect_at_safepoint_compacting(roots, pinned) }
    }
}

impl Drop for DetachedContext {
    /// Destroys the heap, or leaks it while a [`RootPin`](super::RootPin)
    /// is alive.
    fn drop(&mut self) {
        if self.heap().pinned_root_count() == 0 {
            // SAFETY: from `Box::into_raw` in `new` (a `MaybeUninit` of the
            // same layout, initialised there), freed once, here; the window
            // is not used again.
            drop(unsafe { Box::from_raw(self.inner.as_ptr()) });
        }
    }
}

impl core::fmt::Debug for DetachedContext {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_tuple("DetachedContext").field(self.heap()).finish()
    }
}
