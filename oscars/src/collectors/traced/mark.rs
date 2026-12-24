//! The mark phase's sink, written once over the two things the collectors
//! do differently: the object header ([`MarkBits`]) and the heap
//! ([`Space`]).

use core::ptr::NonNull;

use hashbrown::HashMap;
use rust_alloc::vec::Vec;

use super::id::{HeapId, ObjectId};
use super::root::RootTable;
use super::trace::{EdgeSink, GcBox, Tracer, VTable};
use super::weak_table::{ContextKey, WeakTable};

/// What marking reads and writes in a collector's object header.
pub(crate) trait MarkBits {
    fn vtable(&self) -> &'static VTable;

    /// The allocation's identity; checks an ephemeron registration.
    fn id(&self) -> ObjectId;

    fn is_marked(&self) -> bool;

    /// Freed or moved away, but kept mapped by a poison mode.
    #[inline]
    fn is_dead(&self) -> bool {
        self.id().is_dead()
    }

    /// Marks the object; whether it was unmarked. A first mark this cycle
    /// also drops the pin a previous cycle left: pins are per cycle.
    fn try_mark(&self) -> bool;

    /// The object must not move this cycle.
    fn pin(&self);
}

/// A collector's heap, as marking sees it.
pub(crate) trait Space {
    type Header: MarkBits;

    /// The live object starting exactly at `word`, if any, rebuilt from the
    /// heap's own memory: an integer read out of opaque memory carries no
    /// provenance to dereference.
    fn live_slot_at(&self, word: usize) -> Option<NonNull<u8>>;
}

/// The header of the object at `ptr`.
///
/// # Safety
/// `ptr` must be the start of an object whose header is `H` and stays
/// readable for `'a`.
#[inline]
pub(crate) unsafe fn header<'a, H>(ptr: NonNull<u8>) -> &'a H {
    // SAFETY: guaranteed by the caller.
    unsafe { &(*ptr.cast::<GcBox<H, ()>>().as_ptr()).header }
}

/// Hooks for a collector's per-object bookkeeping during marking. Each
/// defaults to nothing.
pub(crate) trait MarkObserver<S> {
    /// `ptr`, just taken off the worklist, is about to be traced.
    #[inline]
    fn tracing(&mut self, _ptr: NonNull<u8>) {}

    /// The value of the ephemeron at `ptr` is about to be traced.
    #[inline]
    fn probing(&mut self, _ptr: NonNull<u8>) {}

    /// An edge reached `ptr`; `newly_marked` if this marked it.
    #[inline]
    fn reached(&mut self, _space: &S, _ptr: NonNull<u8>, _newly_marked: bool) {}
}

impl<S> MarkObserver<S> for () {}

/// Conservative-scan accounting: how many words were examined, how many
/// looked like live objects, and how many of those were already reachable
/// precisely (so retained nothing extra).
#[cfg(feature = "scan-stats")]
#[derive(Default, Clone, Copy, Debug)]
pub struct ScanStats {
    pub candidates: u64,
    pub matches: u64,
    pub already_marked: u64,
}

#[cfg(feature = "scan-stats")]
impl core::ops::AddAssign for ScanStats {
    fn add_assign(&mut self, other: Self) {
        self.candidates += other.candidates;
        self.matches += other.matches;
        self.already_marked += other.already_marked;
    }
}

/// The `[scan-stats]` line. `match_rate` is not a number with no
/// candidates; print it only when there were some.
#[cfg(feature = "scan-stats")]
impl core::fmt::Display for ScanStats {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "[scan-stats] candidates={} matches={} already_marked={} retained_extra={} \
             match_rate={:.6}%",
            self.candidates,
            self.matches,
            self.already_marked,
            self.matches.saturating_sub(self.already_marked),
            100.0 * self.matches as f64 / self.candidates as f64,
        )
    }
}

/// Mark-phase sink: greys unmarked objects onto a worklist.
pub(crate) struct MarkSink<'a, S: Space, O = ()> {
    #[cfg(feature = "scan-stats")]
    pub(crate) stats: ScanStats,
    /// Classifies conservative root candidates by exact slot-start match;
    /// no per-cycle index to build.
    space: &'a S,
    /// Resolves [`TracedRef`](super::TracedRef) edges. Nothing writes it
    /// during marking.
    weaks: &'a WeakTable,
    /// The marking context's id, to ignore another context's `TracedRef`.
    heap: HeapId,
    /// Heap verification: every edge must name an object of `space`.
    verify: bool,
    /// The first edge verification found naming no object of `space`. It
    /// is not marked: the bit would land in another heap's header, which
    /// that heap's next collection would trust.
    foreign: Option<NonNull<u8>>,
    worklist: Vec<NonNull<u8>>,
    /// Total objects greyed this cycle; the ephemeron fixpoint uses it to
    /// detect progress.
    marked: usize,
    /// Reached ephemerons whose key is not reached yet, by key: the head of
    /// the key's list in `waiters`. Tracing a key probes exactly its own
    /// ephemerons, so each is probed once whatever order the keys are
    /// reached in.
    waiting: HashMap<NonNull<u8>, usize>,
    waiters: Vec<Waiter>,
    /// In a compacting collection, every object pinned so far: compaction
    /// leaves them untouched (see [`hold_pinned`](Self::hold_pinned)).
    held: Option<Vec<NonNull<u8>>>,
    pub(crate) observer: O,
}

/// An ephemeron waiting for its key, and the next one waiting for the same
/// key.
#[derive(Clone, Copy)]
struct Waiter {
    ptr: NonNull<u8>,
    ops: &'static EphemeronOps,
    next: Option<usize>,
}

#[cfg(test)]
std::thread_local! {
    static PROBES: core::cell::Cell<usize> = const { core::cell::Cell::new(0) };
}

/// Ephemeron probes on this thread since the last call.
#[cfg(test)]
pub(crate) fn take_probe_count() -> usize {
    PROBES.with(|p| p.replace(0))
}

impl<'a, S: Space, O: MarkObserver<S>> MarkSink<'a, S, O> {
    /// A sink marking in `space`; `verify` checks every edge lands in it.
    pub(crate) fn new(
        space: &'a S,
        weaks: &'a WeakTable,
        heap: HeapId,
        verify: bool,
        observer: O,
    ) -> Self {
        Self {
            #[cfg(feature = "scan-stats")]
            stats: ScanStats::default(),
            space,
            weaks,
            heap,
            verify,
            foreign: None,
            worklist: Vec::new(),
            marked: 0,
            waiting: HashMap::new(),
            waiters: Vec::new(),
            held: None,
            observer,
        }
    }

    /// Records every pin for a compacting collection, adding to `held`, the
    /// objects an earlier marking of the same cycle held.
    pub(crate) fn holding_pinned(mut self, held: Vec<NonNull<u8>>) -> Self {
        self.held = Some(held);
        self
    }

    /// The pinned objects compaction must not touch, sorted by address;
    /// empty unless [`holding_pinned`](Self::holding_pinned).
    pub(crate) fn take_held(&mut self) -> Vec<NonNull<u8>> {
        self.held.take().unwrap_or_default()
    }

    /// Panics if an edge named no object of this heap: a handle of another
    /// context stored in one of this context's objects.
    pub(crate) fn assert_no_foreign_edge(&self) {
        if let Some(ptr) = self.foreign {
            panic!(
                "[heap-verify] an edge names {ptr:p}, not an object of this heap: \
                 a handle from another context was stored in it"
            );
        }
    }

    /// Traces everything currently greyed. Tracing a key some reached
    /// ephemerons wait on probes them.
    fn drain(&mut self) {
        while let Some(ptr) = self.worklist.pop() {
            self.observer.tracing(ptr);
            // SAFETY: the object is live and its vtable was installed at
            // allocation for its concrete type.
            let trace = unsafe { header::<S::Header>(ptr) }.vtable().trace;
            // SAFETY: `ptr` is a live `GcBox` for the vtable's type.
            unsafe { trace(ptr, &mut Tracer::new(self)) };
            if !self.waiting.is_empty()
                && let Some(head) = self.waiting.remove(&ptr)
            {
                let mut next = Some(head);
                while let Some(index) = next {
                    let waiter = self.waiters[index];
                    self.probe(waiter.ptr, waiter.ops);
                    next = waiter.next;
                }
            }
        }
    }

    /// Traces the value of the reached ephemeron at `ptr` if its key is
    /// reached.
    fn probe(&mut self, ptr: NonNull<u8>, ops: &'static EphemeronOps) {
        #[cfg(test)]
        PROBES.with(|p| p.set(p.get() + 1));
        self.observer.probing(ptr);
        let weaks = self.weaks;
        // SAFETY: the registration's ops were built for this object's type.
        unsafe { (ops.probe)(ptr, weaks, &mut Tracer::new(self)) };
    }

    /// Marks everything reachable: the root table's entries (pinning the
    /// pinned ones), `trace_roots`, then whatever `seed` adds, then the
    /// ephemeron fixpoint. A value is retained only once its key is known
    /// reachable, and marking a value can make further keys reachable.
    ///
    /// Returns the values of the marked ephemerons whose key stayed
    /// unmarked: the collection finalizes and drops them with its dead.
    pub(crate) fn mark(
        &mut self,
        roots: &RootTable,
        trace_roots: impl FnOnce(&mut Tracer<'_>),
        seed: impl FnOnce(&mut Self),
        ephemerons: &[EphemeronEntry],
    ) -> Vec<OrphanedValue> {
        for (ptr, pinned) in roots.iter() {
            self.edge(ptr);
            // A pinned entry backs a borrow into the object.
            if pinned {
                self.pin(ptr);
            }
        }
        trace_roots(&mut Tracer::new(self));
        seed(self);
        self.drain();
        self.ephemeron_fixpoint(ephemerons);
        self.hold_pinned(ephemerons);

        let weaks = self.weaks;
        ephemerons
            .iter()
            .filter(|&entry| {
                // SAFETY: header bytes stay readable; the id check rejects
                // swept and recycled slots.
                let header = unsafe { header::<S::Header>(entry.ptr) };
                header.id() == entry.id
                    && header.is_marked()
                    // SAFETY: a live ephemeron of the entry's type.
                    && unsafe { (entry.ops.key_died)(entry.ptr, weaks) }
            })
            .map(|entry| OrphanedValue {
                ptr: entry.ptr,
                ops: entry.ops,
            })
            .collect()
    }

    /// A pinned object may be borrowed by its embedder, so compaction must
    /// not run its `relocate`, whose `&mut` would alias that borrow. Its
    /// edges then stay as they are, so this pins what it points at too:
    /// its direct children, and the value of a reached ephemeron.
    fn hold_pinned(&mut self, ephemerons: &[EphemeronEntry]) {
        let Some(mut held) = self.held.take() else {
            return;
        };
        held.sort_unstable();
        held.dedup();
        let mut pins = PinEdges::<S::Header>(core::marker::PhantomData);
        for &ptr in &held {
            // SAFETY: a pinned object is marked, so live.
            let trace = unsafe { header::<S::Header>(ptr) }.vtable().trace;
            // SAFETY: `ptr` is a live `GcBox` for the vtable's type.
            unsafe { trace(ptr, &mut Tracer::new(&mut pins)) };
        }
        for entry in ephemerons {
            // SAFETY: header bytes stay readable.
            let header = unsafe { header::<S::Header>(entry.ptr) };
            if header.id() == entry.id
                && header.is_marked()
                && held.binary_search(&entry.ptr).is_ok()
            {
                // SAFETY: a live ephemeron of the entry's type.
                unsafe { (entry.ops.probe)(entry.ptr, self.weaks, &mut Tracer::new(&mut pins)) };
            }
        }
        self.held = Some(held);
    }

    /// Retains the value of every reached ephemeron whose key is reached,
    /// until nothing new is. A reached ephemeron is probed at once if its
    /// key is reached, else when tracing reaches the key. Only ephemerons
    /// not reached themselves are looked at again, once per round.
    fn ephemeron_fixpoint(&mut self, ephemerons: &[EphemeronEntry]) {
        let weaks = self.weaks;
        let mut unreached: Vec<&EphemeronEntry> = ephemerons.iter().collect();
        loop {
            let before = self.marked;
            unreached.retain(|entry| {
                // SAFETY: header bytes stay readable.
                let eph = unsafe { header::<S::Header>(entry.ptr) };
                if eph.id() != entry.id {
                    // Swept or recycled: never reached this cycle.
                    return false;
                }
                if !eph.is_marked() {
                    return true;
                }
                // SAFETY: a live ephemeron of the entry's type.
                if let Some(key) = unsafe { (entry.ops.key)(entry.ptr, weaks) } {
                    // SAFETY: the weak table holds only live objects.
                    if unsafe { header::<S::Header>(key) }.is_marked() {
                        self.probe(entry.ptr, entry.ops);
                    } else {
                        let index = self.waiters.len();
                        let next = self.waiting.insert(key, index);
                        self.waiters.push(Waiter {
                            ptr: entry.ptr,
                            ops: entry.ops,
                            next,
                        });
                    }
                }
                false
            });
            self.drain();
            if self.marked == before {
                break;
            }
        }
        self.waiting.clear();
        self.waiters.clear();
    }
}

impl<S: Space, O: MarkObserver<S>> EdgeSink for MarkSink<'_, S, O> {
    fn maybe_edge(&mut self, word: usize) {
        #[cfg(feature = "scan-stats")]
        {
            self.stats.candidates += 1;
        }
        if word == 0 {
            return;
        }
        let Some(ptr) = self.space.live_slot_at(word) else {
            return;
        };
        // SAFETY: a live slot start is an object header.
        let header = unsafe { header::<S::Header>(ptr) };
        // A poison mode keeps freed and moved-from slots mapped: no object.
        if header.is_dead() {
            return;
        }
        #[cfg(feature = "scan-stats")]
        {
            self.stats.matches += 1;
            if header.is_marked() {
                self.stats.already_marked += 1;
            }
        }
        self.edge(ptr);
        // The word holding the address cannot be rewritten.
        self.pin(ptr);
    }

    #[inline]
    fn edge(&mut self, ptr: NonNull<u8>) {
        if self.verify && self.space.live_slot_at(ptr.addr().get()) != Some(ptr) {
            self.foreign.get_or_insert(ptr);
            return;
        }
        // SAFETY: every edge points at a live object.
        let newly_marked = unsafe { header::<S::Header>(ptr) }.try_mark();
        if newly_marked {
            self.marked += 1;
            self.worklist.push(ptr);
        }
        self.observer.reached(self.space, ptr, newly_marked);
    }

    #[inline]
    fn traced_edge(&mut self, key: ContextKey) {
        if let Some(ptr) = key.resolve(self.weaks, self.heap) {
            self.edge(ptr);
        }
    }

    #[inline]
    fn pin(&mut self, ptr: NonNull<u8>) {
        if self.verify && self.space.live_slot_at(ptr.addr().get()) != Some(ptr) {
            return;
        }
        // SAFETY: only reported for an edge already passed to `edge`.
        unsafe { header::<S::Header>(ptr) }.pin();
        if let Some(held) = &mut self.held {
            held.push(ptr);
        }
    }

    #[inline]
    fn heap_id(&self) -> Option<HeapId> {
        Some(self.heap)
    }
}

/// Pins what every reported edge names.
struct PinEdges<H>(core::marker::PhantomData<H>);

impl<H: MarkBits> EdgeSink for PinEdges<H> {
    fn edge(&mut self, ptr: NonNull<u8>) {
        // SAFETY: an edge of a marked object names a live object.
        unsafe { header::<H>(ptr) }.pin();
    }

    /// The weak table entry is rewritten by compaction itself.
    fn traced_edge(&mut self, _key: ContextKey) {}
}

/// The edges a collection's `trace_roots` reported, kept so that marking
/// can run again after finalizers without calling it twice.
#[cfg(feature = "windowed")]
#[derive(Default)]
pub(crate) struct RootLog(Vec<RootEdge>);

#[cfg(feature = "windowed")]
#[derive(Clone, Copy)]
enum RootEdge {
    Edge(NonNull<u8>),
    Traced(ContextKey),
    Word(usize),
    Pin(NonNull<u8>),
}

#[cfg(feature = "windowed")]
impl RootLog {
    /// Runs `trace_roots` on `tracer`, recording what it reports.
    pub(crate) fn record(
        &mut self,
        tracer: &mut Tracer<'_>,
        trace_roots: impl FnOnce(&mut Tracer<'_>),
    ) {
        let mut recorder = Recorder {
            inner: &mut *tracer.sink,
            log: &mut self.0,
        };
        trace_roots(&mut Tracer::new(&mut recorder));
    }

    /// Reports the recorded edges to `tracer` again.
    pub(crate) fn replay(&self, tracer: &mut Tracer<'_>) {
        for &edge in &self.0 {
            match edge {
                RootEdge::Edge(ptr) => tracer.sink.edge(ptr),
                RootEdge::Traced(key) => tracer.sink.traced_edge(key),
                RootEdge::Word(word) => tracer.sink.maybe_edge(word),
                RootEdge::Pin(ptr) => tracer.sink.pin(ptr),
            }
        }
    }
}

/// Forwards to the marking sink and records into a [`RootLog`].
#[cfg(feature = "windowed")]
struct Recorder<'s> {
    inner: &'s mut dyn EdgeSink,
    log: &'s mut Vec<RootEdge>,
}

#[cfg(feature = "windowed")]
impl EdgeSink for Recorder<'_> {
    fn edge(&mut self, ptr: NonNull<u8>) {
        self.log.push(RootEdge::Edge(ptr));
        self.inner.edge(ptr);
    }

    fn traced_edge(&mut self, key: ContextKey) {
        self.log.push(RootEdge::Traced(key));
        self.inner.traced_edge(key);
    }

    fn maybe_edge(&mut self, word: usize) {
        self.log.push(RootEdge::Word(word));
        self.inner.maybe_edge(word);
    }

    fn pin(&mut self, ptr: NonNull<u8>) {
        self.log.push(RootEdge::Pin(ptr));
        self.inner.pin(ptr);
    }

    fn heap_id(&self) -> Option<HeapId> {
        self.inner.heap_id()
    }
}

/// One `Ephemeron<K, V>` type's operations, type-erased. Each takes the
/// address of a live ephemeron of that type.
pub(crate) struct EphemeronOps {
    /// The fixpoint step: traces the value if the key is marked.
    pub(crate) probe: unsafe fn(NonNull<u8>, &WeakTable, &mut Tracer<'_>),
    /// The key object, if it is still alive: indexes the ephemeron by key
    /// in the fixpoint.
    pub(crate) key: unsafe fn(NonNull<u8>, &WeakTable) -> Option<NonNull<u8>>,
    /// After marking: whether the ephemeron still holds a value though its
    /// key is unmarked or already gone.
    pub(crate) key_died: unsafe fn(NonNull<u8>, &WeakTable) -> bool,
    /// Runs the value's finalizer (`Trace::run_finalizer`).
    pub(crate) finalize_value: unsafe fn(NonNull<u8>),
    /// Drops the value, leaving the ephemeron empty.
    pub(crate) drop_value: unsafe fn(NonNull<u8>),
}

/// One registered ephemeron.
pub(crate) struct EphemeronEntry {
    pub(crate) ptr: NonNull<u8>,
    pub(crate) id: ObjectId,
    pub(crate) ops: &'static EphemeronOps,
}

/// The value of an ephemeron that survives a collection its key does not.
/// The collection destroys it with its dead objects: finalized with them,
/// before any drop, then dropped.
#[derive(Clone, Copy)]
pub(crate) struct OrphanedValue {
    ptr: NonNull<u8>,
    ops: &'static EphemeronOps,
}

impl OrphanedValue {
    /// # Safety
    /// The ephemeron is live and its value not yet dropped.
    pub(crate) unsafe fn finalize(self) {
        // SAFETY: guaranteed by the caller.
        unsafe { (self.ops.finalize_value)(self.ptr) }
    }

    /// Whether the ephemeron still holds a value though its key is
    /// unmarked or gone.
    ///
    /// # Safety
    /// The ephemeron is live.
    pub(crate) unsafe fn key_died(self, weaks: &WeakTable) -> bool {
        // SAFETY: guaranteed by the caller.
        unsafe { (self.ops.key_died)(self.ptr, weaks) }
    }

    /// # Safety
    /// The ephemeron is live, and nothing borrows its value.
    pub(crate) unsafe fn drop_value(self) {
        // SAFETY: guaranteed by the caller.
        unsafe { (self.ops.drop_value)(self.ptr) }
    }
}
