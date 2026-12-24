//! The [`Trace`] contract, the per-type vtable, and the tracer handed to
//! `Trace` impls.

use core::ptr::NonNull;

use rust_alloc::vec::Vec;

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

/// Heap representation of a GC-managed value: the collector's header `H`,
/// then the value.
#[repr(C)]
pub struct GcBox<H, T: ?Sized> {
    pub(crate) header: H,
    pub(crate) value: T,
}

/// Per-type erased operations, stored once in a `static` rather than as
/// function pointers per object.
pub(crate) struct VTable {
    /// Concrete type name, for heap-verifier diagnostics.
    pub(crate) type_name: fn() -> &'static str,
    /// The concrete type's id, from `typeid::of`, which is sound for a type
    /// carrying a branded lifetime; `core::any::TypeId::of` would require
    /// `T: 'static` and so could not identify `Node<'gc>`. A function rather
    /// than a value because `typeid::of` is not `const`.
    pub(crate) type_id: fn() -> core::any::TypeId,
    pub(crate) trace: unsafe fn(NonNull<u8>, &mut Tracer<'_>),
    pub(crate) drop_in_place: unsafe fn(NonNull<u8>),
    /// Whether a dead object is handed to `drop_in_place`.
    pub(crate) drop_kind: DropKind,
}

/// When the collector runs a dead object's `drop_in_place`.
#[derive(Clone, Copy, Debug)]
pub(crate) enum DropKind {
    /// No drop glue: a dead object is freed, never dropped.
    Never,
    /// `core::mem::needs_drop::<T>()`: always dropped.
    Always,
}

impl DropKind {
    /// `Always` for a type with drop glue, else `Never`.
    pub(crate) const fn of<T>() -> Self {
        if core::mem::needs_drop::<T>() {
            Self::Always
        } else {
            Self::Never
        }
    }

    /// Whether a dead object of this kind is handed to `drop_in_place`.
    #[inline]
    pub(crate) fn applies(self) -> bool {
        match self {
            Self::Never => false,
            Self::Always => true,
        }
    }
}

impl VTable {
    /// The vtable of a `GcBox<H, T>`: the collector's header `H` fixes
    /// where the value sits.
    pub(crate) const fn of<H, T: Trace + Finalize>() -> &'static VTable {
        trait HasVTable<H> {
            const VTABLE: VTable;
        }
        impl<H, T: Trace + Finalize> HasVTable<H> for T {
            const VTABLE: VTable = VTable {
                type_name: || core::any::type_name::<T>(),
                type_id: || typeid::of::<T>(),
                trace: |ptr, tracer| {
                    // SAFETY: caller guarantees `ptr` is a live `GcBox<H, T>`.
                    unsafe { &(*ptr.cast::<GcBox<H, T>>().as_ptr()).value }.trace(tracer);
                },
                drop_in_place: |ptr| {
                    // SAFETY: caller guarantees `ptr` is a dead `GcBox<H, T>`,
                    // dropped once; the slot is not reused until freed.
                    unsafe { core::ptr::drop_in_place(ptr.cast::<GcBox<H, T>>().as_ptr()) }
                },
                drop_kind: DropKind::of::<T>(),
            };
        }
        &<T as HasVTable<H>>::VTABLE
    }
}

pub(crate) mod sealed {
    use core::ptr::NonNull;

    /// What the shared tracer needs from a collector's handle.
    pub trait Edge {
        /// The object's address.
        fn edge_ptr(&self) -> NonNull<u8>;
    }

    /// Rebuilds a collector's sized handle from an object's address.
    pub trait FromEdge {
        /// # Safety
        /// `ptr` must be a live object of the handle's type, in a context
        /// the caller's window belongs to.
        unsafe fn from_edge_ptr(ptr: NonNull<u8>) -> Self;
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

impl<'a> Tracer<'a> {
    #[inline]
    pub(crate) fn new(sink: &'a mut dyn EdgeSink) -> Self {
        Self { sink }
    }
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

/// Sink that records edges instead of marking. Used by the verifiers, which
/// skip conservative words.
pub(crate) struct EdgeCollector {
    pub(crate) out: Vec<NonNull<u8>>,
}

impl EdgeCollector {
    pub(crate) fn new() -> Self {
        Self { out: Vec::new() }
    }
}

impl EdgeSink for EdgeCollector {
    #[inline]
    fn edge(&mut self, ptr: NonNull<u8>) {
        self.out.push(ptr);
    }
}
