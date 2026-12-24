//! Compaction: after the sweep, move the live objects out of sparse pools and
//! rewrite every reference to them, so the emptied pools can be released.
//!
//! References live in five places, and each is rewritten here:
//!
//! - the root table, which `PersistentRoot` reaches by index;
//! - the weak table, which `Weak`/`PersistentWeak` reach by index;
//! - the ephemeron registry;
//! - heap edges, through each object's [`Trace::relocate`](super::Trace::relocate);
//! - whatever roots the embedder holds, through `relocate_roots`.
//!
//! An object is moved only if nothing points at it through an edge that
//! cannot be rewritten: such edges pin their target during marking.

use core::ptr::NonNull;

use rust_alloc::vec::Vec;

use super::GcContext;
use super::Relocator;
use super::gc::{GcBox, GcHeader};
use super::heap::{self, Evacuation, Heap};
use crate::collectors::traced::ObjectId;
use crate::collectors::traced::trace::Forwarding;
use crate::collectors::traced::verify::verify_no_stale_edges;

/// A pool at most this full, by live slots, is a candidate for evacuation.
const EVACUATE_BELOW_PERCENT: usize = 50;

impl Forwarding for Evacuation {
    #[inline]
    fn forward(&self, ptr: NonNull<u8>) -> Option<NonNull<u8>> {
        Evacuation::forward(self, ptr)
    }
}

/// # Safety
/// `ptr` must be a slot holding an initialised `GcBox`.
unsafe fn header<'a>(ptr: NonNull<u8>) -> &'a GcHeader {
    // SAFETY: guaranteed by the caller.
    unsafe { &(*ptr.cast::<GcBox<()>>().as_ptr()).header }
}

/// What one compaction did.
#[derive(Default, Clone, Copy, Debug)]
pub(crate) struct CompactionReport {
    /// Objects moved.
    pub(crate) moved: usize,
    /// Sparse slabs left alone because they hold a pinned object.
    pub(crate) kept_by_pins: usize,
}

impl GcContext {
    /// Evacuates sparse pools and rewrites every reference to a moved
    /// object; `None` if no pool was worth evacuating.
    ///
    /// Runs after the sweep and before empty pools are released. The caller
    /// guarantees that, apart from what `relocate_roots` rewrites, nothing
    /// outside the heap and the collector's own tables refers to a heap
    /// object.
    ///
    /// With [`Poison::keeps_moved`](crate::collectors::config::Poison),
    /// moved-from slots stay allocated with their header stamped
    /// [`ObjectId::MOVED`], so a handle the collector was never told about
    /// panics by name instead of reading recycled memory.
    ///
    /// `held`, sorted, are the objects marking pinned: their embedder may
    /// borrow them, so they are neither moved nor relocated, and marking
    /// pinned their children so that their edges stay valid.
    pub(super) fn compact(
        &self,
        heap: &mut Heap,
        relocate_roots: impl FnOnce(&mut Relocator<'_>),
        held: &[NonNull<u8>],
    ) -> Option<CompactionReport> {
        let movable = |ptr: NonNull<u8>| {
            // SAFETY: a live slot holds an initialised `GcBox`.
            let header = unsafe { header(ptr) };
            !header.is_dead() && !header.pinned.get()
        };
        let mut evacuation = heap.plan_evacuation(EVACUATE_BELOW_PERCENT, movable)?;
        let mut report = CompactionReport {
            moved: 0,
            kept_by_pins: evacuation.kept_unmovable(),
        };
        // Every source is movable: planning skipped any slot that is not,
        // and any pool holding one.
        let movable: Vec<NonNull<u8>> = heap.evacuation_sources(&evacuation).collect();
        for ptr in movable {
            // SAFETY: a source is a live slot holding an initialised `GcBox`.
            let align = unsafe { header(ptr) }.vtable.align;
            // Out of memory: stop moving. Whatever already moved is still
            // rewritten below; the rest simply stays where it is.
            let Ok(_new) = heap::evacuate(heap, &mut evacuation, ptr, align) else {
                break;
            };
            report.moved += 1;
            #[cfg(feature = "heap-stats")]
            self.alloc_order.borrow_mut().moved(ptr, _new);
        }
        if self.poison.keeps_moved() {
            for old in evacuation.moved_sources() {
                // SAFETY: the old slot still holds the header bytes copied
                // from; only the id is overwritten.
                unsafe { (*old.cast::<GcBox<()>>().as_ptr()).header.alloc_id = ObjectId::MOVED };
            }
        } else {
            heap.finish_evacuation(&evacuation);
        }

        let forward = |ptr| evacuation.forward(ptr);
        self.roots.borrow_mut().relocate(forward);
        self.weaks.borrow_mut().relocate(forward);
        for entry in self.ephemerons.borrow_mut().iter_mut() {
            if let Some(new) = forward(entry.ptr) {
                entry.ptr = new;
            }
        }
        let mut relocator = Relocator {
            forwarding: &evacuation,
        };
        relocate_roots(&mut relocator);
        for ptr in heap.iter_live_slots() {
            // SAFETY: a live slot holds an initialised `GcBox`.
            let header = unsafe { header(ptr) };
            if header.is_dead() || (header.pinned.get() && held.binary_search(&ptr).is_ok()) {
                continue;
            }
            // SAFETY: the vtable matches the slot's type, and between
            // windows nothing else refers to it: what an embedder may borrow
            // is held.
            unsafe { (header.vtable.relocate)(ptr, &mut relocator) };
        }

        if self.verify_heap {
            // SAFETY: every live slot holds a `GcBox`.
            unsafe {
                verify_no_stale_edges(
                    &*heap,
                    heap.iter_live_slots(),
                    &self.weaks.borrow(),
                    self.heap_id,
                );
            }
        }
        Some(report)
    }
}
