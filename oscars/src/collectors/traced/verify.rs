//! The heap verifier (`GcConfig::verify_heap`), written once over the
//! collector's header and heap. Each check walks every edge of the live
//! objects and panics naming the types involved; with `std` it also prints
//! each offending pair.

use core::ptr::NonNull;

use rust_alloc::vec::Vec;

use super::id::HeapId;
use super::mark::{MarkBits, header};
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
