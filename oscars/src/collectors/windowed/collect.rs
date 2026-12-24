//! One collection: mark, verify, sweep, finalize, mark again if a finalizer
//! ran, destroy, compact, then pacing.

use core::ptr::NonNull;

use rust_alloc::vec::Vec;

use super::gc::{self, GcBox, GcHeader};
use super::gc_stats::Kind;
use super::heap::{self, Heap};
use super::pacing::Cycle;
#[cfg(feature = "heap-stats")]
use super::stats;
use super::{GcContext, Locality, Relocator, Tracer};
use crate::collectors::common::Timer;
use crate::collectors::traced::ObjectId;
use crate::collectors::traced::mark::{MarkSink, OrphanedValue, RootLog};
use crate::collectors::traced::unwind::{AbortOnUnwind, DeferredPanic};
use crate::collectors::traced::verify::verify_marked_edges;
use crate::collectors::traced::weak_table::ClearWeak;

/// # Safety
/// `ptr` must be a slot whose header is initialised.
unsafe fn header<'a>(ptr: NonNull<u8>) -> &'a GcHeader {
    // SAFETY: guaranteed by the caller.
    unsafe { &(*ptr.cast::<GcBox<()>>().as_ptr()).header }
}

impl GcContext {
    /// Marks from the root table and `trace_roots`, sweeps, and compacts
    /// only when `relocate_roots` is given.
    ///
    /// A panic out of a finalizer or `Drop` is resumed once the collection
    /// is complete; any other panic aborts (see
    /// [`traced::unwind`](crate::collectors::traced::unwind)).
    pub(super) fn collect_impl<F, R>(&self, trace_roots: F, relocate_roots: Option<R>)
    where
        F: FnOnce(&mut Tracer<'_>),
        R: FnOnce(&mut Relocator<'_>),
    {
        let mut abort = AbortOnUnwind::arm();
        let timer = Timer::start();
        self.collect_requested.set(false);
        self.collections.set(self.collections.get() + 1);
        let compacting = relocate_roots.is_some();

        let heap = self.heap.borrow();
        // Held for the whole mark phase: `TracedRef` edges resolve through it.
        let weaks = self.weaks.borrow();
        #[cfg(feature = "heap-stats")]
        let locality = stats::LocalityProbe::new(
            self.alloc_order.as_ptr().cast_const(),
            self.young_boundary.get(),
        );
        #[cfg(not(feature = "heap-stats"))]
        let locality = ();
        let mut sink: MarkSink<'_, Heap, Locality> =
            MarkSink::new(&heap, &weaks, self.heap_id, self.verify_heap, locality);
        if compacting {
            sink = sink.holding_pinned(Vec::new());
        }
        let mut root_log = RootLog::default();
        let orphans = sink.mark(
            &self.roots.borrow(),
            |tracer| root_log.record(tracer, trace_roots),
            |_| {},
            &self.ephemerons.borrow(),
        );
        let held = sink.take_held();
        #[cfg(feature = "heap-stats")]
        let (mark_nanos, locality, generations) = {
            let mut generations = sink.observer.generations;
            generations.allocated = self.next_alloc_id.peek().raw() - self.young_boundary.get();
            // Nothing allocates during a collection, so everything allocated
            // from here on is young at the next one.
            self.young_boundary.set(self.next_alloc_id.peek().raw());
            (timer.total(), sink.observer.counts, generations)
        };

        if self.verify_heap {
            // A failed check reports a heap that is already broken: it
            // unwinds rather than aborts.
            abort.disarm();
            sink.assert_no_foreign_edge();
            // SAFETY: every live slot holds a `GcBox`.
            unsafe {
                verify_marked_edges::<gc::GcHeader>(heap.iter_live_slots(), &weaks, self.heap_id);
            }
            abort = AbortOnUnwind::arm();
        }

        #[cfg(feature = "scan-stats")]
        {
            let mut acc = self.scan_stats.get();
            acc += sink.stats;
            self.scan_stats.set(acc);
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
                // be finalized or dropped a second time.
                !header.is_dead() && !was_marked
            })
            .collect();
        drop(heap);
        drop(weaks);

        let mut panicked = DeferredPanic::default();
        let (dead, orphans, held) = if self.finalize(&dead, &orphans, &mut panicked) {
            self.remark(dead, orphans, &root_log, held, compacting)
        } else {
            (dead, orphans, held)
        };
        self.drop_dead(&dead, &orphans, ClearWeak::Own, &mut panicked);

        // Drop registrations for ephemerons that did not survive.
        self.ephemerons.borrow_mut().retain(|entry| {
            // SAFETY: header bytes remain readable after the value is dropped.
            let current = unsafe { header(entry.ptr) }.alloc_id;
            current == entry.id
        });

        // `GcConfig::poison` keeps dead and moved-from slots mapped, so a
        // stale handle hits a poisoned header instead of recycled memory.
        let poison_swept = self.poison.keeps_freed();

        let mut heap = self.heap.borrow_mut();
        if !poison_swept {
            for ptr in dead {
                heap.free_slot(ptr);
            }
        }
        let kind = if compacting {
            Kind::Compacting
        } else {
            Kind::NonMoving
        };
        let _compaction = relocate_roots.and_then(|r| self.compact(&mut heap, r, &held));
        #[cfg(all(test, not(feature = "immix")))]
        if let Some(report) = &_compaction {
            let mut sum = self.compactions.get();
            sum.moved += report.moved;
            sum.kept_by_pins += report.kept_by_pins;
            self.compactions.set(sum);
        }
        if !poison_swept {
            heap.drop_empty_pools();
        }
        let live_bytes = heap::live_bytes(&heap);
        let pause_nanos = timer.total();
        #[cfg(feature = "heap-stats")]
        {
            let mut acc = self.heap_stats.get();
            acc.record_cycle(
                &heap,
                &locality,
                &generations,
                _compaction.as_ref(),
                mark_nanos,
                pause_nanos,
            );
            self.heap_stats.set(acc);
        }
        drop(heap);

        let mut pacer = self.pacer.borrow_mut();
        pacer.record(&Cycle {
            #[cfg(feature = "std")]
            charged: self.allowance.charged(),
            live: live_bytes,
            #[cfg(feature = "std")]
            mutator_nanos: self.mutator.ran_before(&timer),
            #[cfg(feature = "std")]
            collection_nanos: pause_nanos,
        });
        self.allowance.restart(pacer.allowance());
        drop(pacer);
        self.stats.borrow_mut().record_pause(kind, pause_nanos);
        self.mutator.resume();
        abort.disarm();
        panicked.resume();
    }

    /// Marks again after finalizers ran, from the root table and the edges
    /// `trace_roots` reported the first time: a finalizer may have stored a
    /// dead object where marking now reaches it. Whatever it reaches lives
    /// on, already finalized. Returns the rest of `dead`, the orphaned values
    /// whose key is still unreached, and `held` with this marking's pins.
    fn remark(
        &self,
        mut dead: Vec<NonNull<u8>>,
        mut orphans: Vec<OrphanedValue>,
        root_log: &RootLog,
        held: Vec<NonNull<u8>>,
        compacting: bool,
    ) -> (Vec<NonNull<u8>>, Vec<OrphanedValue>, Vec<NonNull<u8>>) {
        let heap = self.heap.borrow();
        let weaks = self.weaks.borrow();
        let mut sink: MarkSink<'_, Heap> = MarkSink::new(&heap, &weaks, self.heap_id, false, ());
        if compacting {
            sink = sink.holding_pinned(held);
        }
        // Its orphans are not new: an ephemeron reached only now was dead,
        // and finalized its value with itself.
        let _ = sink.mark(
            &self.roots.borrow(),
            |tracer| root_log.replay(tracer),
            |_| {},
            &self.ephemerons.borrow(),
        );
        let held = sink.take_held();
        drop(sink);
        // SAFETY: header bytes of a dead object stay readable.
        dead.retain(|&ptr| !unsafe { header(ptr) }.marked.get());
        // SAFETY: each orphan's ephemeron was marked by the first marking,
        // so it is not among the dead.
        orphans.retain(|&orphan| unsafe { orphan.key_died(&weaks) });
        for ptr in heap.iter_live_slots() {
            // SAFETY: slot is live, so its header is initialised.
            unsafe { header(ptr) }.marked.set(false);
        }
        (dead, orphans, held)
    }

    /// Runs the finalizer of every one of `dead`, objects that are all
    /// unreachable, whose type [needs it](super::Trace::needs_finalize), and of
    /// each of `orphans`, the values of live ephemerons whose key died,
    /// while all are intact. Whether any finalizer ran.
    ///
    /// The heap stays borrowed meanwhile, so a finalizer that allocates
    /// panics.
    fn finalize(
        &self,
        dead: &[NonNull<u8>],
        orphans: &[OrphanedValue],
        panicked: &mut DeferredPanic,
    ) -> bool {
        let _no_alloc = self.heap.borrow();
        let mut ran = !orphans.is_empty();
        panicked.for_each(dead, |&ptr| {
            // SAFETY: header bytes of a dead object stay readable.
            let header = unsafe { header(ptr) };
            if header.needs_finalize {
                ran = true;
                // SAFETY: unreachable and not yet dropped, and nothing is
                // dropped before every finalizer has run.
                unsafe { (header.vtable.finalize)(ptr) };
            }
        });
        panicked.for_each(orphans, |orphan| {
            // SAFETY: the ephemeron is live and its value not yet dropped.
            unsafe { orphan.finalize() };
        });
        ran
    }

    /// Stamps every one of `dead`, finalized, [`ObjectId::FREED`], then
    /// drops those with drop glue and each of `orphans`, in no particular
    /// order. `clear_weak` says which weak entries of `dead` are cleared:
    /// their own in a collection, none at teardown. Frees nothing.
    ///
    /// The heap stays borrowed meanwhile, so a `Drop` that allocates
    /// panics.
    fn drop_dead(
        &self,
        dead: &[NonNull<u8>],
        orphans: &[OrphanedValue],
        clear_weak: ClearWeak,
        panicked: &mut DeferredPanic,
    ) {
        let _no_alloc = self.heap.borrow();
        for &ptr in dead {
            // SAFETY: an unreachable object; nothing else borrows its header.
            let header = unsafe { &mut (*ptr.cast::<GcBox<()>>().as_ptr()).header };
            // Poison every id BEFORE the first drop: a `Weak` to the object
            // reports dead even if the slot is never reused, and in debug
            // builds a `Drop` that dereferences another dead object panics
            // instead of reading it.
            header.alloc_id = ObjectId::FREED;
            if matches!(clear_weak, ClearWeak::Own) {
                // Clear the weak entry now, while the slab is still mapped:
                // the sweep may hand the page back to the OS.
                if let Some(index) = header.weak_index.get() {
                    self.weaks.borrow_mut().clear(index);
                }
                #[cfg(feature = "heap-stats")]
                self.alloc_order.borrow_mut().forget(ptr);
            }
        }

        panicked.for_each(dead, |&ptr| {
            // SAFETY: header bytes stay readable.
            let vtable = unsafe { header(ptr) }.vtable;
            if vtable.drop_kind.applies() {
                // SAFETY: unreachable, finalized and not yet dropped.
                unsafe { (vtable.drop_in_place)(ptr) };
            }
        });
        panicked.for_each(orphans, |orphan| {
            // SAFETY: the ephemeron is live; nothing borrows it mid-collection.
            unsafe { orphan.drop_value() };
        });
    }

    /// Destroys `dead`, objects that are all unreachable, under the
    /// [finalization contract](super::Trace#finalization-and-destruction):
    /// [finalizes](Self::finalize) them all, then
    /// [drops](Self::drop_dead) them. Returns the first panic out of a
    /// finalizer or `Drop`, for the caller to resume once its heap is
    /// consistent.
    pub(super) fn destroy(
        &self,
        dead: &[NonNull<u8>],
        orphans: &[OrphanedValue],
        clear_weak: ClearWeak,
    ) -> DeferredPanic {
        let abort = AbortOnUnwind::arm();
        let mut panicked = DeferredPanic::default();
        self.finalize(dead, orphans, &mut panicked);
        self.drop_dead(dead, orphans, clear_weak, &mut panicked);
        abort.disarm();
        panicked
    }
}
