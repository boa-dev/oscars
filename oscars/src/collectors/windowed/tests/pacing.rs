// `windowed`-only tests of pacing: what allocation is charged and when a
// collection is requested.

use super::super::pacing::HEAP_LIMIT_FLOOR;
use super::*;

/// About a KiB, so a heap limit's worth takes about a thousand allocations,
/// which Miri can afford.
#[allow(dead_code, reason = "only its size matters")]
struct Blob([u64; 120]);
// SAFETY: contains no `Gc`.
unsafe impl Trace for Blob {
    fn trace(&self, _: &mut Tracer<'_>) {}
}
impl Finalize for Blob {}

/// Bytes one [`Blob`] is charged.
fn blob_bytes() -> usize {
    charge_of(|mc| {
        let _ = mc.alloc(Blob([0; 120]));
    })
}

/// Allocations are charged the bytes the heap hands out, header included:
/// the `mempool3` size class that fits the `GcBox`.
#[test]
fn allocations_are_charged_their_size() {
    let (leaf_box, blob_box) = (size_of::<GcBox<Leaf>>(), size_of::<GcBox<Blob>>());
    let expected = {
        assert_eq!(
            (leaf_box, blob_box),
            (32, 984),
            "precondition: the sizes the size classes below were picked for"
        );
        // The 32-byte class fits exactly; 984 rounds up to the 1 KiB class.
        (32, 1024)
    };
    let (leaf, blob) = (leaf_bytes(), blob_bytes());
    assert_eq!((leaf, blob), expected, "(Leaf, Blob) charges");
    let both = charge_of(|mc| {
        let _ = mc.alloc(Leaf(0));
        let _ = mc.alloc(Blob([0; 120]));
    });
    assert_eq!(both, leaf + blob, "charges add up");
}

/// Before the first collection the heap limit is the floor: a collection
/// is requested once `HEAP_LIMIT_FLOOR` bytes are charged, not before.
#[test]
fn the_first_collection_is_requested_at_the_floor() {
    let blob = blob_bytes();
    let ctx = GcContext::with_config(test_config());
    ctx.mutate(|mc| {
        let mut charged = 0;
        while !mc.collect_requested() {
            let _ = mc.alloc(Blob([0; 120]));
            charged += blob;
        }
        assert!(
            (HEAP_LIMIT_FLOOR..HEAP_LIMIT_FLOOR + blob).contains(&charged),
            "requested after {charged} bytes"
        );
    });
}
