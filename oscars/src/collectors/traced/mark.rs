//! The mark phase's sink, written once over the two things the collectors
//! do differently: the object header ([`MarkBits`]) and the heap
//! ([`Space`]).

use core::ptr::NonNull;

use rust_alloc::vec::Vec;

use super::id::ObjectId;
use super::root::RootTable;
use super::trace::{EdgeSink, GcBox, Tracer, VTable};

/// What marking reads and writes in a collector's object header.
pub(crate) trait MarkBits {
    fn vtable(&self) -> &'static VTable;

    /// The allocation's identity.
    fn id(&self) -> ObjectId;

    fn is_marked(&self) -> bool;

    /// Freed, but kept mapped by a poison mode.
    #[inline]
    fn is_dead(&self) -> bool {
        self.id().is_dead()
    }

    /// Marks the object; whether it was unmarked.
    fn try_mark(&self) -> bool;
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

/// Mark-phase sink: greys unmarked objects onto a worklist.
pub(crate) struct MarkSink<'a, S: Space> {
    /// Classifies conservative root candidates by exact slot-start match;
    /// no per-cycle index to build.
    space: &'a S,
    /// Heap verification: every edge must name an object of `space`.
    verify: bool,
    /// The first edge verification found naming no object of `space`. It
    /// is not marked: the bit would land in another heap's header, which
    /// that heap's next collection would trust.
    foreign: Option<NonNull<u8>>,
    worklist: Vec<NonNull<u8>>,
}

impl<'a, S: Space> MarkSink<'a, S> {
    /// A sink marking in `space`; `verify` checks every edge lands in it.
    pub(crate) fn new(space: &'a S, verify: bool) -> Self {
        Self {
            space,
            verify,
            foreign: None,
            worklist: Vec::new(),
        }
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

    /// Traces everything currently greyed.
    fn drain(&mut self) {
        while let Some(ptr) = self.worklist.pop() {
            // SAFETY: the object is live and its vtable was installed at
            // allocation for its concrete type.
            let trace = unsafe { header::<S::Header>(ptr) }.vtable().trace;
            // SAFETY: `ptr` is a live `GcBox` for the vtable's type.
            unsafe { trace(ptr, &mut Tracer::new(self)) };
        }
    }

    /// Marks everything reachable: the root table's entries, `trace_roots`,
    /// then whatever `seed` adds.
    pub(crate) fn mark(
        &mut self,
        roots: &RootTable,
        trace_roots: impl FnOnce(&mut Tracer<'_>),
        seed: impl FnOnce(&mut Self),
    ) {
        for ptr in roots.iter() {
            self.edge(ptr);
        }
        trace_roots(&mut Tracer::new(self));
        seed(self);
        self.drain();
    }
}

impl<S: Space> EdgeSink for MarkSink<'_, S> {
    fn maybe_edge(&mut self, word: usize) {
        if word == 0 {
            return;
        }
        let Some(ptr) = self.space.live_slot_at(word) else {
            return;
        };
        // SAFETY: a live slot start is an object header.
        let header = unsafe { header::<S::Header>(ptr) };
        // A poison mode keeps freed slots mapped: no object.
        if header.is_dead() {
            return;
        }
        self.edge(ptr);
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
            self.worklist.push(ptr);
        }
    }
}
