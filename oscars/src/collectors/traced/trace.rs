//! The [`Trace`] contract, the per-type vtable, and the tracer handed to
//! `Trace` impls.

use core::ptr::NonNull;

use rust_alloc::vec::Vec;

use super::id::HeapId;
use super::root::{Mutator, TracedRef};
use super::weak_table::{ContextKey, WeakTable};

pub use crate::collectors::common::Finalize;

/// Marks every GC pointer reachable from `self`.
///
/// # Safety
///
/// An implementation MUST visit every `Gc` it owns, exactly once. Missing an
/// edge lets the collector free a reachable object.
///
/// # Finalization and destruction
///
/// A collection, and the context's teardown, destroys a batch of dead
/// objects in three phases:
///
/// 1. every dead object whose type [needs it](Self::needs_finalize) is
///    finalized: its own [`Finalize::finalize`], then
///    [`finalize_fields`](Self::finalize_fields), which runs the finalizers
///    of everything it owns by value (fields, container elements; never
///    across a `Gc` edge, whose target is finalized as its own object);
///    and so is the value of every surviving ephemeron whose key died, with
///    [`run_finalizer`](Self::run_finalizer);
///
///    If any finalizer ran, a collection then marks again from its roots:
///    a finalizer may have stored a dead object where marking reaches it.
///    Whatever that reaches is revived, already finalized, and leaves the
///    batch; its finalizer runs again when it next dies;
/// 2. every dead object is marked freed;
/// 3. every dead object with drop glue is dropped, in no particular order,
///    and so is each of those ephemeron values, which leaves the ephemeron
///    empty.
///
/// So a finalizer sees every other dead object intact, and a `Drop` of a
/// GC-managed value must not dereference another GC object, through a `Gc`:
/// it may already be dropped. Cleanup that reads another
/// object belongs in `Finalize`. An `unsafe impl` promises this for the
/// type's `Drop`; the derive forbids `Drop` on the type outright. In debug
/// builds a `Gc` dereference panics with `[use-after-free]`, because the
/// whole batch is marked freed before the first drop.
///
/// A finalizer or `Drop` must not allocate in the context collecting: it
/// panics. Under `std` each finalizer and `Drop` runs inside
/// `catch_unwind`, and the first panic resumes once the collection is
/// complete. Any other panic during a collection, such as one from
/// [`trace`](Self::trace), aborts the process, as does every panic without
/// `std`.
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
    /// containers ask their elements; leaf types and handles (`Gc`, `Weak`)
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
    /// `Finalize::finalize`, then `Trace::finalize_fields`.
    pub(crate) finalize: unsafe fn(NonNull<u8>),
    pub(crate) drop_in_place: unsafe fn(NonNull<u8>),
    /// Whether a dead object is handed to `drop_in_place`.
    pub(crate) drop_kind: DropKind,
}

/// When the collector runs a dead object's `drop_in_place`.
#[derive(Clone, Copy, Debug)]
pub(crate) enum DropKind {
    /// No drop glue: a dead object is finalized and freed, never dropped.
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
                finalize: |ptr| {
                    // SAFETY: caller guarantees `ptr` is a `GcBox<H, T>` not yet dropped.
                    let value = unsafe { &(*ptr.cast::<GcBox<H, T>>().as_ptr()).value };
                    Finalize::finalize(value);
                    Trace::finalize_fields(value);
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

    /// Reports the strong edge a [`TracedRef`] holds: marks its referent, if
    /// it is still alive and belongs to this context.
    #[inline]
    pub fn visit_traced<T>(&mut self, traced: &TracedRef<T>) {
        self.sink.traced_edge(traced.key());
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

    /// Reports every edge `stack` holds.
    ///
    /// # Panics
    ///
    /// If `stack` belongs to another context than the one collecting.
    ///
    /// # Safety
    ///
    /// Each edge's object is live: every collection since the edge was
    /// pushed has traced it, here or through another edge.
    #[inline]
    pub unsafe fn visit_edge_stack(&mut self, stack: &EdgeStack) {
        if self.sink.heap_id().is_some_and(|heap| heap != stack.heap) {
            foreign_edge_stack();
        }
        for &edge in &stack.edges {
            match edge {
                EdgeRepr::Exact(ptr) => self.sink.edge(ptr),
                EdgeRepr::Conservative(word) => self.sink.maybe_edge(word),
            }
        }
    }
}

pub(crate) trait EdgeSink {
    fn edge(&mut self, ptr: NonNull<u8>);

    /// Resolves a [`TracedRef`]'s weak-table entry and reports its referent
    /// as an edge. A stale entry, or one from another context, reports
    /// nothing.
    fn traced_edge(&mut self, key: ContextKey);

    /// Treats `word` as a possible object address, marking it only if it is
    /// the start of a live slot. Default: ignore.
    fn maybe_edge(&mut self, _word: usize) {}

    /// The context whose heap this sink reports into, if it checks.
    fn heap_id(&self) -> Option<HeapId> {
        None
    }
}

/// The edges of values held outside the heap, innermost last: an embedder
/// roots a value of any type by pushing its edges and reporting the stack
/// with [`Tracer::visit_edge_stack`] at each collection. Bound to one
/// context, checked on every push and visit.
#[derive(Debug)]
pub struct EdgeStack {
    heap: HeapId,
    edges: Vec<EdgeRepr>,
}

impl EdgeStack {
    /// An empty stack for `mc`'s context. It takes the window, not a
    /// `HeapId`, so a stack is bound only to a heap its caller has open.
    #[must_use]
    pub fn new<'gc, M: Mutator<'gc>>(mc: &M) -> Self {
        Self {
            heap: mc.window_heap_id(),
            edges: Vec::new(),
        }
    }

    /// Pushes the edges `value` reports, resolving its `TracedRef`s through
    /// `mc`. Allocates only when the stack grows past its high-water mark.
    ///
    /// # Panics
    ///
    /// If `mc` belongs to another context than the stack.
    #[inline]
    pub fn push<'gc, M: Mutator<'gc>, T: Trace + ?Sized>(&mut self, mc: &M, value: &T) {
        mc.push_edges(value, self);
    }

    /// The number of edges held, to [`truncate`](Self::truncate) back to.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.edges.len()
    }

    /// Whether no edge is held.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.edges.is_empty()
    }

    /// Drops the edges pushed after the stack held `len`.
    #[inline]
    pub fn truncate(&mut self, len: usize) {
        self.edges.truncate(len);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EdgeRepr {
    /// A `Gc`, or the live referent of a `TracedRef`.
    Exact(NonNull<u8>),
    /// A word the value reported conservatively.
    Conservative(usize),
}

#[cold]
#[inline(never)]
fn foreign_edge_stack() -> ! {
    panic!("edge stack used in a different GcContext")
}

/// Sink that records edges instead of marking. Used by the verifiers, which
/// skip conservative words, and by [`push_edges`], which keeps them.
pub(crate) struct EdgeCollector<'w, O = Vec<NonNull<u8>>> {
    pub(crate) out: O,
    weaks: &'w WeakTable,
    heap: HeapId,
}

impl<'w> EdgeCollector<'w> {
    /// A collector resolving `TracedRef` edges of context `heap` through
    /// `weaks`.
    pub(crate) fn new(weaks: &'w WeakTable, heap: HeapId) -> Self {
        Self {
            out: Vec::new(),
            weaks,
            heap,
        }
    }
}

/// Where an [`EdgeCollector`] records what it is told.
pub(crate) trait EdgeOut {
    fn exact(&mut self, ptr: NonNull<u8>);
    fn conservative(&mut self, _word: usize) {}
}

impl EdgeOut for Vec<NonNull<u8>> {
    #[inline]
    fn exact(&mut self, ptr: NonNull<u8>) {
        self.push(ptr);
    }
}

impl EdgeOut for &mut Vec<EdgeRepr> {
    #[inline]
    fn exact(&mut self, ptr: NonNull<u8>) {
        self.push(EdgeRepr::Exact(ptr));
    }

    #[inline]
    fn conservative(&mut self, word: usize) {
        self.push(EdgeRepr::Conservative(word));
    }
}

impl<O: EdgeOut> EdgeSink for EdgeCollector<'_, O> {
    #[inline]
    fn edge(&mut self, ptr: NonNull<u8>) {
        self.out.exact(ptr);
    }

    #[inline]
    fn traced_edge(&mut self, key: ContextKey) {
        if let Some(ptr) = key.resolve(self.weaks, self.heap) {
            self.out.exact(ptr);
        }
    }

    #[inline]
    fn maybe_edge(&mut self, word: usize) {
        self.out.conservative(word);
    }

    #[inline]
    fn heap_id(&self) -> Option<HeapId> {
        Some(self.heap)
    }
}

/// Pushes the edges `value` reports onto `stack`, resolving `TracedRef`
/// edges of context `heap` through `weaks`. Backs [`EdgeStack::push`].
#[inline]
pub(crate) fn push_edges<T: Trace + ?Sized>(
    value: &T,
    weaks: &WeakTable,
    heap: HeapId,
    stack: &mut EdgeStack,
) {
    if heap != stack.heap {
        foreign_edge_stack();
    }
    let mut sink = EdgeCollector {
        out: &mut stack.edges,
        weaks,
        heap,
    };
    value.trace(&mut Tracer::new(&mut sink));
}

/// Words stored as plain bytes, aligned for `usize`: memory the collector
/// has no `Trace` impl for, for the conservative-scan tests.
#[cfg(test)]
#[repr(C)]
pub(crate) struct OpaqueWords<const N: usize> {
    _align: [usize; 0],
    bytes: [[u8; core::mem::size_of::<usize>()]; N],
}

#[cfg(test)]
impl<const N: usize> OpaqueWords<N> {
    pub(crate) fn new(words: [usize; N]) -> Self {
        Self {
            _align: [],
            bytes: words.map(usize::to_ne_bytes),
        }
    }

    pub(crate) fn bytes(&self) -> &[u8] {
        self.bytes.as_flattened()
    }
}
