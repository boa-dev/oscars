//! One collection: mark, verify, sweep, destroy, then pacing.

use core::ptr::NonNull;

use rust_alloc::vec::Vec;

use super::gc::{self, GcBox, GcHeader};
use super::heap::Heap;
use super::pacing::HEAP_LIMIT_FLOOR;
use super::{GcContext, Tracer};
use crate::collectors::traced::ObjectId;
use crate::collectors::traced::mark::MarkSink;
use crate::collectors::traced::unwind::AbortOnUnwind;
use crate::collectors::traced::verify::verify_marked_edges;

/// # Safety
/// `ptr` must be a slot whose header is initialised.
unsafe fn header<'a>(ptr: NonNull<u8>) -> &'a GcHeader {
    // SAFETY: guaranteed by the caller.
    unsafe { &(*ptr.cast::<GcBox<()>>().as_ptr()).header }
}

impl GcContext {
    /// Marks from the root table and `trace_roots`, and sweeps.
    ///
    /// A panic during it aborts (see
    /// [`traced::unwind`](crate::collectors::traced::unwind)).
    pub(super) fn collect_impl<F>(&self, trace_roots: F)
    where
        F: FnOnce(&mut Tracer<'_>),
    {
        let mut abort = AbortOnUnwind::arm();
        self.collect_requested.set(false);
        self.collections.set(self.collections.get() + 1);

        let heap = self.heap.borrow();
        let mut sink: MarkSink<'_, Heap> = MarkSink::new(&heap, self.verify_heap);
        sink.mark(&self.roots.borrow(), trace_roots, |_| {});

        if self.verify_heap {
            // A failed check reports a heap that is already broken: it
            // unwinds rather than aborts.
            abort.disarm();
            sink.assert_no_foreign_edge();
            // SAFETY: every live slot holds a `GcBox`.
            unsafe {
                verify_marked_edges::<gc::GcHeader>(heap.iter_live_slots());
            }
            abort = AbortOnUnwind::arm();
        }

        drop(sink);

        // Sweep: everything unmarked dies; reset marks.
        let dead: Vec<NonNull<u8>> = heap
            .iter_live_slots()
            .filter(|&ptr| {
                // SAFETY: slot is live, so its header is initialised.
                let header = unsafe { header(ptr) };
                let was_marked = header.marked.replace(false);
                // In poison mode swept slots are kept mapped; they must not
                // be dropped a second time.
                !header.is_dead() && !was_marked
            })
            .collect();
        drop(heap);

        self.drop_dead(&dead);

        // `GcConfig::poison` keeps dead slots mapped, so a stale handle hits
        // a poisoned header instead of recycled memory.
        let poison_swept = self.poison.keeps_freed();

        let mut heap = self.heap.borrow_mut();
        if !poison_swept {
            for ptr in dead {
                heap.free_slot(ptr);
            }
        }
        if !poison_swept {
            heap.drop_empty_pools();
        }
        drop(heap);

        self.allowance.restart(HEAP_LIMIT_FLOOR);
        abort.disarm();
    }

    /// Stamps every one of `dead` [`ObjectId::FREED`], then drops those
    /// with drop glue, in no particular order. Frees nothing.
    ///
    /// The heap stays borrowed meanwhile, so a `Drop` that allocates
    /// panics.
    fn drop_dead(&self, dead: &[NonNull<u8>]) {
        let _no_alloc = self.heap.borrow();
        for &ptr in dead {
            // SAFETY: an unreachable object; nothing else borrows its header.
            let header = unsafe { &mut (*ptr.cast::<GcBox<()>>().as_ptr()).header };
            // Poison every id BEFORE the first drop: in debug builds a
            // `Drop` that dereferences another dead object panics instead
            // of reading it.
            header.alloc_id = ObjectId::FREED;
        }

        for &ptr in dead {
            // SAFETY: header bytes stay readable.
            let vtable = unsafe { header(ptr) }.vtable;
            if vtable.drop_kind.applies() {
                // SAFETY: unreachable and not yet dropped.
                unsafe { (vtable.drop_in_place)(ptr) };
            }
        }
    }

    /// Destroys `dead`, objects that are all unreachable, under the
    /// [destruction contract](crate::collectors::traced::Trace#destruction):
    /// [drops](Self::drop_dead) them. A panic out of a `Drop` aborts.
    pub(super) fn destroy(&self, dead: &[NonNull<u8>]) {
        let abort = AbortOnUnwind::arm();
        self.drop_dead(dead);
        abort.disarm();
    }
}
