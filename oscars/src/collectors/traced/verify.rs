//! The heap verifier (`GcConfig::verify_heap`), written once over the
//! collector's header and heap. Each check walks every edge of the live
//! objects and panics naming the types involved; with `std` it also prints
//! each offending pair.

use core::ptr::NonNull;

use rust_alloc::vec::Vec;

use super::id::HeapId;
use super::mark::{MarkBits, Space, header};
use super::trace::{EdgeCollector, Tracer};
use super::weak_table::WeakTable;

/// After marking: every edge out of a marked object among `live` points at
/// another marked object. A violation means some type's `Trace` impl misses
/// a field, so the object would be freed while still referenced.
///
/// # Safety
/// Every pointer in `live` must be an allocated object of a heap whose
/// header is `H`.
pub(crate) unsafe fn verify_marked_edges<H: MarkBits>(
    live: impl Iterator<Item = NonNull<u8>>,
    weaks: &WeakTable,
    heap_id: HeapId,
) {
    let mut bad: Vec<(&'static str, &'static str)> = Vec::new();
    for ptr in live {
        // SAFETY: guaranteed by the caller.
        let referrer = unsafe { header::<H>(ptr) };
        if referrer.is_dead() || !referrer.is_marked() {
            continue;
        }
        // SAFETY: checked not dead above.
        for edge in unsafe { edges_of(referrer, ptr, weaks, heap_id) } {
            // SAFETY: an edge always names an object of this heap.
            let child = unsafe { header::<H>(edge) };
            if !child.is_marked() {
                bad.push((
                    (referrer.vtable().type_name)(),
                    (child.vtable().type_name)(),
                ));
            }
        }
    }
    if bad.is_empty() {
        return;
    }
    bad.sort_unstable();
    bad.dedup();
    #[cfg(feature = "std")]
    for (from, to) in &bad {
        eprintln!("[heap-verify] unmarked edge: {from} -> {to}");
    }
    panic!("[heap-verify] {} dangling edge kinds: {bad:?}", bad.len());
}

/// After evacuation: every edge out of a live object lands on the start of
/// a live object. A violation means a `Trace` impl claimed to relocate an
/// edge it did not rewrite.
///
/// # Safety
/// Every pointer in `live` must be an allocated object of `heap`.
pub(crate) unsafe fn verify_no_stale_edges<S: Space>(
    heap: &S,
    live: impl Iterator<Item = NonNull<u8>>,
    weaks: &WeakTable,
    heap_id: HeapId,
) {
    let mut bad: Vec<&'static str> = Vec::new();
    for ptr in live {
        // SAFETY: guaranteed by the caller.
        let referrer = unsafe { header::<S::Header>(ptr) };
        if referrer.is_dead() {
            continue;
        }
        // SAFETY: checked not dead above.
        let stale = unsafe { edges_of(referrer, ptr, weaks, heap_id) }.any(|edge| {
            // SAFETY: read only once known to be a live object's start.
            heap.live_slot_at(edge.addr().get()).is_none()
                || unsafe { header::<S::Header>(edge) }.is_dead()
        });
        if stale {
            bad.push((referrer.vtable().type_name)());
        }
    }
    if bad.is_empty() {
        return;
    }
    bad.sort_unstable();
    bad.dedup();
    #[cfg(feature = "std")]
    for from in &bad {
        eprintln!("[heap-verify] stale edge after compaction from {from}");
    }
    panic!(
        "[heap-verify] {} types kept stale edges: {bad:?}",
        bad.len()
    );
}

/// The edges `Trace` reports for the object at `ptr`.
///
/// # Safety
/// `ptr` must be an allocated, not dead object whose header is `header`.
unsafe fn edges_of<H: MarkBits>(
    header: &H,
    ptr: NonNull<u8>,
    weaks: &WeakTable,
    heap_id: HeapId,
) -> impl Iterator<Item = NonNull<u8>> {
    let mut edges = EdgeCollector::new(weaks, heap_id);
    // SAFETY: guaranteed by the caller; the vtable was installed for the
    // object's type.
    unsafe { (header.vtable().trace)(ptr, &mut Tracer::new(&mut edges)) };
    edges.out.into_iter()
}
