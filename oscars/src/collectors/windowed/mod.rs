//! A mark-and-sweep collector with an **unbranded** context.
//!
//! Design:
//!
//! - **[`GcContext`] carries no lifetime brand.** `Default::default()` works,
//!   it can be returned by value and stored in an embedder's struct. A
//!   context cannot mint a fresh lifetime from a plain function, and both a
//!   closure-scoped constructor and a caller-supplied guard were rejected as
//!   embedder-hostile.
//! - **Windows are branded.** [`GcContext::mutate`] is generative per call,
//!   so a [`Gc`] cannot escape its window.
//! - **Collection only happens between windows.** [`GcContext::collect`]
//!   takes `&mut self` while [`mutate`](GcContext::mutate) takes `&self`, so
//!   the borrow checker rejects collecting inside a window. That is what
//!   makes every `Gc` live for its whole window and removes the need for
//!   reference counting and `trace_non_roots` root inference.
//! - **Roots are explicit and lifetime-erased.** [`PersistentRoot`] over a
//!   [`Rootable`] family can hold an object *graph* across windows, which a
//!   root naming the branded type cannot.
//! - **The allocator checks alignment, rejects oversize, and detects double
//!   frees.**
//!
//! - **[`collect_compacting`](GcContext::collect_compacting) compacts;
//!   [`collect`](GcContext::collect) does not move anything.** After the
//!   sweep, live objects in sparse slabs move into denser ones of the same
//!   size class and every reference is rewritten: the root and weak tables
//!   by index, heap edges through [`Trace::relocate`]. Relocation is opt-in
//!   per type (`#[derive(Trace)]` opts in); anything reached through an
//!   edge that cannot be rewritten — a type that has not opted in, an `Rc`,
//!   a hash-map key, an unsized handle, a conservative word — is pinned and
//!   stays put.
//!
//! A finalizer may revive a dead object by storing it where marking reaches
//! it: when any finalizer ran, the collection marks again from the roots
//! and keeps whatever that reaches. A finalizer or `Drop` must not allocate
//! (it panics). Under `std`, a panic out of a finalizer or `Drop` is
//! resumed once the collection is complete. Any other panic during a
//! collection, such as one from a `Trace` impl, aborts, and so does every
//! panic without `std`, where nothing can be caught.
//!
//! ```
//! use oscars::collectors::windowed::{GcContext, Rootable, Trace, Finalize, Tracer};
//!
//! struct Counter(u32);
//! unsafe impl Trace for Counter {
//!     fn trace(&self, _: &mut Tracer<'_>) {}
//! }
//! impl Finalize for Counter {}
//!
//! enum CounterFamily {}
//! impl Rootable for CounterFamily {
//!     type Branded<'gc> = Counter;
//! }
//!
//! let mut ctx = GcContext::default();
//! let root = ctx.mutate(|mc| mc.root_persistent::<CounterFamily>(mc.alloc(Counter(7))));
//! ctx.collect();
//! ctx.mutate(|mc| assert_eq!(root.fetch(&mc).0, 7));
//! ```

mod collect;
mod compact;
mod detached;
mod gc;
mod gc_stats;
mod heap;
mod mutation;
mod pacing;
mod root;
#[cfg(feature = "heap-stats")]
mod stats;
mod weak;
mod weak_map;

#[cfg(test)]
mod tests;

pub use crate::collectors::alloc_error::AllocError;
pub use crate::collectors::config::{CollectTrigger, ConfigError, GcConfig, Poison};
#[cfg(feature = "std")]
pub use crate::collectors::membalancer::Pacing;
pub use crate::collectors::membalancer::Tuning;
#[cfg(feature = "scan-stats")]
pub use crate::collectors::traced::ScanStats;
pub use crate::collectors::traced::{
    EdgeStack, Finalize, GcCell, GcPointer, GcRef, GcRefCell, GcRefMut, HeapId, Mutator, ObjectId,
    PersistentRoot, Relocator, RootHandle, RootPin, Rootable, Trace, TracedRef, Tracer, Write,
    field, unsize, variant,
};
pub use detached::DetachedContext;
pub use gc::Gc;
pub use gc_stats::{GcStats, PauseStats};
pub use mutation::MutationContext;
pub use root::Root;
#[cfg(feature = "heap-stats")]
pub use stats::{EdgeLocality, Generations, HeapStats};
pub use weak::{Ephemeron, PersistentWeak, Weak};
pub use weak_map::{WeakMap, WeakSet};

use core::cell::{Cell, RefCell};
use core::marker::PhantomData;
use core::ptr::NonNull;

use heap::Heap;
use rust_alloc::rc::Rc;
use rust_alloc::vec::Vec;

use gc::GcBox;

use crate::collectors::common::MutatorClock;
#[cfg(feature = "heap-stats")]
use crate::collectors::traced::mark::MarkObserver;
use crate::collectors::traced::mark::{EphemeronEntry, Space};
use crate::collectors::traced::trace::CompactingRoots;
use crate::collectors::traced::weak_table::WeakTable;
use crate::collectors::traced::{IdCounter, RootTable};
use pacing::{Allowance, Pacer};

impl Space for Heap {
    type Header = gc::GcHeader;

    #[inline]
    fn live_slot_at(&self, word: usize) -> Option<NonNull<u8>> {
        Heap::live_slot_at(self, word)
    }
}

/// What marking records besides marks: edge locality with `heap-stats`.
#[cfg(feature = "heap-stats")]
type Locality = stats::LocalityProbe;
#[cfg(not(feature = "heap-stats"))]
type Locality = ();

#[cfg(feature = "heap-stats")]
impl MarkObserver<Heap> for stats::LocalityProbe {
    #[inline]
    fn tracing(&mut self, ptr: NonNull<u8>) {
        self.current = Some(ptr);
    }

    #[inline]
    fn probing(&mut self, ptr: NonNull<u8>) {
        self.current = Some(ptr);
    }

    #[inline]
    fn reached(&mut self, heap: &Heap, ptr: NonNull<u8>, newly_marked: bool) {
        self.record(heap, ptr, newly_marked);
    }
}

/// Every object not yet dropped: poisoning keeps dead ones allocated.
fn live_objects(heap: &Heap) -> impl Iterator<Item = NonNull<u8>> + '_ {
    heap.iter_live_slots()
        // SAFETY: a live slot's header is initialised.
        .filter(|ptr| !unsafe { &(*ptr.cast::<GcBox<()>>().as_ptr()).header }.is_dead())
}

/// Owns a garbage-collected heap. Plain value: no lifetime parameter, no
/// guard, no closure required to build one.
pub struct GcContext {
    heap_id: HeapId,
    heap: RefCell<Heap>,
    roots: Rc<RefCell<RootTable>>,
    ephemerons: RefCell<Vec<EphemeronEntry>>,
    weaks: RefCell<WeakTable>,
    next_alloc_id: IdCounter,
    collections: Cell<usize>,
    #[cfg(feature = "scan-stats")]
    scan_stats: Cell<ScanStats>,
    #[cfg(feature = "heap-stats")]
    heap_stats: Cell<HeapStats>,
    #[cfg(feature = "heap-stats")]
    alloc_order: RefCell<stats::AllocOrder>,
    /// `next_alloc_id` at the end of the previous collection.
    #[cfg(feature = "heap-stats")]
    young_boundary: Cell<u64>,
    pacer: RefCell<Pacer>,
    collect_requested: Cell<bool>,
    allowance: Allowance,
    /// When the mutator resumed: the next collection samples its run time.
    mutator: MutatorClock,
    /// Pauses per kind of collection.
    stats: RefCell<GcStats>,
    /// [`GcConfig::verify_heap`].
    verify_heap: bool,
    /// [`GcConfig::poison`].
    poison: Poison,
    /// Every compaction's report, summed, for the tests to check a moving
    /// collection really moved.
    #[cfg(all(test, not(feature = "immix")))]
    compactions: Cell<compact::CompactionReport>,
}

impl Default for GcContext {
    fn default() -> Self {
        Self::with_config(GcConfig::default())
    }
}

impl GcContext {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// A context built and diagnosed as `config` says.
    #[must_use]
    pub fn with_config(config: GcConfig) -> Self {
        let pacer = Pacer::new(config.tuning);
        Self {
            heap_id: HeapId::fresh(),
            heap: RefCell::new(Heap::default().with_page_size(config.page_size.get())),
            roots: Rc::new(RefCell::new(RootTable::default())),
            ephemerons: RefCell::new(Vec::new()),
            weaks: RefCell::new(WeakTable::default()),
            next_alloc_id: IdCounter::default(),
            collections: Cell::new(0),
            collect_requested: Cell::new(false),
            allowance: Allowance::new(pacer.allowance()),
            pacer: RefCell::new(pacer),
            mutator: MutatorClock::new(),
            stats: RefCell::new(GcStats::default()),
            #[cfg(feature = "scan-stats")]
            scan_stats: Cell::new(ScanStats::default()),
            #[cfg(feature = "heap-stats")]
            heap_stats: Cell::new(HeapStats::default()),
            #[cfg(feature = "heap-stats")]
            alloc_order: RefCell::new(stats::AllocOrder::default()),
            #[cfg(feature = "heap-stats")]
            young_boundary: Cell::new(0),
            verify_heap: config.verify_heap,
            poison: config.poison,
            #[cfg(all(test, not(feature = "immix")))]
            compactions: Cell::new(compact::CompactionReport::default()),
        }
    }

    /// Opens a mutation window.
    ///
    /// `'gc` is fresh per call and cannot be named by the caller, so no
    /// [`Gc`] escapes. Note this takes `&self`: handles are tags, not
    /// borrows, so `obj.method(args, ctx)` still compiles inside the window.
    pub fn mutate<R>(&self, f: impl for<'gc> FnOnce(MutationContext<'gc>) -> R) -> R {
        f(MutationContext {
            heap: &self.heap,
            roots: &self.roots,
            ephemerons: &self.ephemerons,
            weaks: &self.weaks,
            next_alloc_id: &self.next_alloc_id,
            collect_requested: &self.collect_requested,
            allowance: &self.allowance,
            #[cfg(feature = "heap-stats")]
            alloc_order: &self.alloc_order,
            heap_id: self.heap_id,
            _brand: PhantomData,
        })
    }

    /// Runs a full mark-and-sweep cycle that does not move anything.
    ///
    /// Takes `&mut self` on purpose: that is what makes calling it from
    /// inside [`mutate`](Self::mutate) a borrow-check error, which in turn is
    /// what guarantees no unrooted `Gc` is ever live across a collection.
    pub fn collect(&mut self) {
        self.collect_impl(|_| {}, None::<fn(&mut Relocator<'_>)>);
    }

    /// [`collect`](Self::collect), then compacts: live objects in sparse
    /// pools move into denser ones so the emptied pools are released.
    ///
    /// `&mut self` also guarantees that the root table and the heap hold
    /// every reference compaction has to rewrite.
    pub fn collect_compacting(&mut self) {
        self.collect_impl(|_| {}, Some(|_: &mut Relocator<'_>| {}));
    }

    /// Collects from inside a long-lived mutation window, tracing the
    /// caller's own roots.
    ///
    /// This exists for embedders whose context holds a window for its entire
    /// lifetime — a long-running interpreter, where [`collect`](Self::collect)
    /// can never be called because the `&'gc` borrow is still outstanding.
    /// `trace_roots` is the caller's opportunity to mark everything reachable
    /// from its own state (VM stack, frames, realm) before the sweep.
    ///
    /// Prefer [`collect`](Self::collect) or [`safepoint`](Self::safepoint).
    /// Those are safe precisely because the borrow checker proves no `Gc` is
    /// live; this shifts that proof onto you.
    ///
    /// # Safety
    ///
    /// Every `Gc` from this context that is live at the moment of the call —
    /// including handles held in Rust locals up the call stack — MUST be
    /// reachable from either the root table or `trace_roots`. Anything else
    /// is swept, and the surviving handle dangles.
    ///
    /// Call it only at a point where the live set is known exactly: the top
    /// of an interpreter dispatch loop, not an arbitrary allocation site.
    /// No [`Write`] (or guard borrowed from one) obtained before the call
    /// may be used after it.
    /// Nor may a reference from [`Ephemeron::value`]: the collection drops
    /// the value if the key died.
    ///
    /// Never moves objects, so a handle reachable from `trace_roots` only
    /// transitively stays valid. See
    /// [`collect_at_safepoint_compacting`](Self::collect_at_safepoint_compacting)
    /// for the variant that compacts.
    pub unsafe fn collect_at_safepoint<F>(&self, trace_roots: F)
    where
        F: FnOnce(&mut Tracer<'_>),
    {
        self.collect_impl(trace_roots, None::<fn(&mut Relocator<'_>)>);
    }

    /// [`collect_at_safepoint`](Self::collect_at_safepoint), then compacts
    /// like [`collect_compacting`](Self::collect_compacting).
    ///
    /// `roots` is the embedder's own state (VM stack, frames, realm) as one
    /// value. It is traced, then everything `pinned` reports is traced
    /// pinned, the heap is collected and compacted, and `roots` is rewritten
    /// in place through its [`Trace::relocate`], which must rewrite exactly
    /// the edges its `trace` reported ([`Relocator::forward`] serves
    /// addresses the embedder encodes itself). Edges `pinned` reports, or
    /// that are reported conservatively, do not move.
    ///
    /// Neither `roots`' `Trace` impl nor `pinned` may allocate or open a
    /// window on this context.
    ///
    /// # Safety
    ///
    /// Everything [`collect_at_safepoint`](Self::collect_at_safepoint)
    /// requires, and more, because objects move: every heap reference held
    /// outside the heap — a `Gc` in a Rust local, a raw or tagged address,
    /// a `&T` borrowed from a heap object — MUST be reported by `roots`
    /// itself (not merely be reachable from it) and be rewritten by its
    /// `relocate`, or be reported by `pinned`. Anything else is left
    /// pointing at the object's old slot.
    pub unsafe fn collect_at_safepoint_compacting<R, P>(&self, roots: &mut R, pinned: P)
    where
        R: Trace + ?Sized,
        P: FnOnce(&mut Tracer<'_>),
    {
        let roots = CompactingRoots::new(roots);
        self.collect_impl(roots.trace(pinned), Some(roots.relocate()));
    }

    /// Collects only if a collection was requested, clearing the request,
    /// and compacts like [`collect_compacting`](Self::collect_compacting).
    ///
    /// This is the **safepoint**: call it between mutation windows, e.g. once
    /// per iteration of an interpreter loop. Returns whether it collected.
    ///
    /// Requests come from [`MutationContext::request_collect`] or from the
    /// [`CollectTrigger`] (see [`set_collect_trigger`](Self::set_collect_trigger)).
    pub fn safepoint(&mut self) -> bool {
        if self.collect_requested.get() {
            self.collect_compacting();
            true
        } else {
            false
        }
    }

    /// Whether a collection is pending.
    #[must_use]
    pub fn collect_requested(&self) -> bool {
        self.collect_requested.get()
    }

    /// Requests a collection at the next [`safepoint`](Self::safepoint).
    ///
    /// Takes `&self`, so it is callable from anywhere — including inside a
    /// mutation window, where collecting itself is impossible. This is what
    /// a free-standing `force_collect()` maps onto: a *request*, not an
    /// immediate collection.
    pub fn request_collect(&self) {
        self.collect_requested.set(true);
    }

    /// Sets what requests a collection. [`CollectTrigger::CollectorRule`],
    /// the default, is the heap limit rule: with `std` MemBalancer's
    /// square-root rule, without it twice the live bytes, at least 1 MiB
    /// either way.
    pub fn set_collect_trigger(&mut self, trigger: CollectTrigger) {
        let fixed = match trigger {
            CollectTrigger::CollectorRule => None,
            CollectTrigger::EveryBytes(bytes) => Some(bytes.get()),
            CollectTrigger::Never => Some(usize::MAX),
        };
        let pacer = self.pacer.get_mut();
        pacer.set_fixed(fixed);
        self.allowance.set_limit(pacer.allowance());
    }

    /// Sets `c`, the heap limit rule's tuning constant, from the next
    /// collection on, replacing [`GcConfig::tuning`].
    #[cfg(all(test, feature = "std"))]
    pub(crate) fn set_heap_limit_tuning(&mut self, tuning: Tuning) {
        self.pacer.get_mut().set_tuning(tuning);
    }

    /// The heap limit rule's inputs and output after the last collection,
    /// and totals since the context was created.
    #[cfg(feature = "std")]
    #[must_use]
    pub fn pacing(&self) -> Pacing {
        self.pacer.borrow().snapshot(self.allowance.charged())
    }

    /// Cumulative conservative-scan accounting.
    #[cfg(feature = "scan-stats")]
    #[must_use]
    pub fn scan_stats(&self) -> ScanStats {
        self.scan_stats.get()
    }

    /// Cumulative fragmentation, occupancy, locality and pause accounting.
    #[cfg(feature = "heap-stats")]
    #[must_use]
    pub fn heap_stats(&self) -> HeapStats {
        self.heap_stats.get()
    }

    /// Cumulative pauses per kind of collection.
    #[must_use]
    pub fn gc_stats(&self) -> GcStats {
        self.stats.borrow().clone()
    }

    /// Number of completed collections.
    #[must_use]
    pub fn collections(&self) -> usize {
        self.collections.get()
    }

    /// Live object count.
    #[must_use]
    pub fn live_count(&self) -> usize {
        live_objects(&self.heap.borrow()).count()
    }

    /// Number of pools the backing allocator currently holds, counting each
    /// large object as one.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn pool_count(&self) -> usize {
        self.heap.borrow().pools_len()
    }

    /// Number of live weak table entries (one per weakly-referenced object).
    #[cfg(test)]
    #[must_use]
    pub(crate) fn weak_entry_count(&self) -> usize {
        self.weaks.borrow().live_entries()
    }

    /// Objects moved and pools kept for their pins, over every compaction.
    #[cfg(all(test, not(feature = "immix")))]
    #[must_use]
    pub(crate) fn compactions(&self) -> compact::CompactionReport {
        self.compactions.get()
    }

    /// Number of registered ephemerons.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn ephemeron_count(&self) -> usize {
        self.ephemerons.borrow().len()
    }

    /// Number of registered roots.
    #[must_use]
    pub fn root_count(&self) -> usize {
        self.roots.borrow().len()
    }

    /// Number of registered roots with a live [`RootPin`]: an embedder
    /// holds a borrow into each one's object.
    #[must_use]
    pub(crate) fn pinned_root_count(&self) -> usize {
        self.roots.borrow().pinned_len()
    }

    /// This context's id, unique per process. Every handle that names a
    /// context ([`RootHandle`], [`TracedRef`], [`PersistentWeak`]) records it
    /// and panics when used with another context.
    #[inline]
    #[must_use]
    pub fn heap_id(&self) -> HeapId {
        self.heap_id
    }
}

impl Drop for GcContext {
    /// Destroys every surviving object, as a collection destroys dead ones.
    /// Without this the heap's slabs would be freed with live destructors
    /// un-run. A panic out of a finalizer or `Drop` is resumed once the
    /// heap is freed.
    ///
    /// Handles that outlive the context see the root table marked dead
    /// first, so reading through one panics instead of dangling.
    fn drop(&mut self) {
        self.roots.borrow_mut().mark_heap_dropped();
        let heap = self.heap.borrow();
        let all: Vec<NonNull<u8>> = live_objects(&heap).collect();
        drop(heap);

        let panicked = self.destroy(
            &all,
            &[],
            crate::collectors::traced::weak_table::ClearWeak::No,
        );

        let mut heap = self.heap.borrow_mut();
        for ptr in all {
            heap.free_slot(ptr);
        }
        drop(heap);
        panicked.resume();
    }
}

impl core::fmt::Debug for GcContext {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("GcContext")
            .field("heap_id", &self.heap_id)
            .field("live", &self.live_count())
            .field("roots", &self.root_count())
            .field("collections", &self.collections.get())
            .finish()
    }
}
