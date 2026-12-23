//! The [`Trace`] contract and the tracer handed to
//! `Trace` impls.

use core::ptr::NonNull;

pub use crate::collectors::common::Finalize;

/// Marks every GC pointer reachable from `self`.
///
/// # Safety
///
/// An implementation MUST visit every `Gc` it owns, exactly once. Missing an
/// edge lets the collector free a reachable object.
///
/// # Destruction
///
/// A collection, and the context's teardown, destroys a batch of dead
/// objects in two phases:
///
/// 1. every dead object is marked freed;
/// 2. every dead object with drop glue is dropped, in no particular order.
///
/// So a `Drop` of a GC-managed value must not dereference another GC
/// object, through a `Gc`: it may already be dropped. An `unsafe impl`
/// promises this for the type's `Drop`; the derive forbids `Drop` on the
/// type outright. In debug builds a `Gc` dereference panics with
/// `[use-after-free]`, because the whole batch is marked freed before the
/// first drop.
///
/// A `Drop` must not allocate in the context collecting: it panics. Any
/// panic during a collection, such as one from [`trace`](Self::trace) or a
/// `Drop`, aborts the process.
pub unsafe trait Trace {
    /// Visits every directly-owned `Gc`.
    fn trace(&self, tracer: &mut Tracer<'_>);

    /// Runs the finalizer of `self` and of everything it owns by value:
    /// [`Finalize::finalize`] on `self`, then
    /// [`finalize_fields`](Self::finalize_fields).
    ///
    /// `#[derive(Trace)]` implements it; containers forward it to their
    /// elements. The default does nothing, so a hand-written `Trace` for a
    /// type with a custom `Finalize` must implement it, or that finalizer
    /// does not run when the type is a field of another object.
    #[inline]
    fn run_finalizer(&self) {}

    /// Runs the finalizers of everything `self` owns by value, but not
    /// `self`'s own: [`run_finalizer`](Self::run_finalizer) on each field
    /// or element. The collector calls it on each dead object right after
    /// that object's [`Finalize::finalize`]. Default: nothing.
    #[inline]
    fn finalize_fields(&self) {}

    /// Whether finalizing a dead `Self` may do anything: its own
    /// [`Finalize::custom`], or any field's or element's `needs_finalize`.
    /// When `false` the collector never calls the finalizer of a dead object
    /// of this type, at a collection or at teardown.
    ///
    /// Defaults to `true`, which is always sound. `#[derive(Trace)]`
    /// computes it from `Finalize::custom` and the traced fields;
    /// containers ask their elements; leaf types and handles (`Gc`)
    /// return `false`. An implementation returning `false` MUST make
    /// [`run_finalizer`](Self::run_finalizer) and
    /// [`finalize_fields`](Self::finalize_fields) no-ops in effect.
    #[inline]
    fn needs_finalize() -> bool
    where
        Self: Sized,
    {
        true
    }
}

pub(crate) mod sealed {
    use core::ptr::NonNull;

    /// What the shared tracer needs from a collector's handle.
    pub trait Edge {
        /// The object's address.
        fn edge_ptr(&self) -> NonNull<u8>;
    }
}

/// A collector's `Gc` handle, as [`Tracer::visit`] takes it. Sealed:
/// implemented by the `Gc` of `windowed`.
pub trait GcPointer: sealed::Edge {}

/// The edge tracer handed to [`Trace::trace`].
///
/// A concrete type wrapping a trait object rather than a generic, so that
/// marking, heap verification and teardown share one `Trace` signature.
pub struct Tracer<'a> {
    pub(crate) sink: &'a mut dyn EdgeSink,
}

impl Tracer<'_> {
    /// Reports one outgoing edge.
    #[inline]
    pub fn visit<P: GcPointer>(&mut self, gc: &P) {
        let ptr = gc.edge_ptr();
        self.sink.edge(ptr);
    }

    /// Conservatively roots `addr`: marks the object starting exactly there,
    /// if any. A word that only looks like an address retains its object for
    /// one cycle; untag tagged pointers first.
    #[inline]
    pub fn visit_conservative_word(&mut self, addr: usize) {
        self.sink.maybe_edge(addr);
    }

    /// [`visit_conservative_word`](Self::visit_conservative_word) for every
    /// aligned word in `bytes`; the unaligned head and tail are skipped.
    pub fn visit_conservative(&mut self, bytes: &[u8]) {
        // SAFETY: every bit pattern is a valid `usize`. At run time the
        // middle is maximal (Miri's symbolic alignment check may shrink it).
        let (_, words, _) = unsafe { bytes.align_to::<usize>() };
        for &word in words {
            self.sink.maybe_edge(word);
        }
    }
}

pub(crate) trait EdgeSink {
    fn edge(&mut self, ptr: NonNull<u8>);

    /// Treats `word` as a possible object address, marking it only if it is
    /// the start of a live slot. Default: ignore.
    fn maybe_edge(&mut self, _word: usize) {}
}
