// `windowed`-only tests of pacing: what allocation is charged and when a
// collection is requested.

use super::super::pacing::HEAP_LIMIT_FLOOR;
#[cfg(feature = "std")]
use super::super::pacing::MIN_HEADROOM;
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

enum BlobFamily {}
impl Rootable for BlobFamily {
    type Branded<'gc> = Blob;
}

/// Bytes one [`Blob`] is charged.
fn blob_bytes() -> usize {
    charge_of(|mc| {
        let _ = mc.alloc(Blob([0; 120]));
    })
}

/// Roots `n` new blobs.
fn root_blobs(mc: MutationContext<'_>, n: usize) -> Vec<PersistentRoot<BlobFamily>> {
    (0..n)
        .map(|_| mc.root_persistent::<BlobFamily>(mc.alloc(Blob([1; 120]))))
        .collect()
}

/// Allocations are charged the bytes the heap hands out, header included:
/// on `mempool3` the size class that fits the `GcBox`, on `immix` its size
/// rounded up to the granule.
#[test]
fn allocations_are_charged_their_size() {
    let (leaf_box, blob_box) = (size_of::<GcBox<Leaf>>(), size_of::<GcBox<Blob>>());
    #[cfg(not(feature = "immix"))]
    let expected = {
        assert_eq!(
            (leaf_box, blob_box),
            (32, 984),
            "precondition: the sizes the size classes below were picked for"
        );
        // The 32-byte class fits exactly; 984 rounds up to the 1 KiB class.
        (32, 1024)
    };
    #[cfg(feature = "immix")]
    let expected = (leaf_box.next_multiple_of(8), blob_box.next_multiple_of(8));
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

/// A collection hands the pacer the bytes the survivors occupy, and starts
/// counting the next cycle from zero.
///
/// Not on `immix`, which keeps no live byte count.
#[cfg(not(feature = "immix"))]
#[test]
fn a_collection_measures_live_bytes() {
    let blob = blob_bytes();
    // Poisoned dead objects stay allocated and count as live.
    let mut ctx = GcContext::with_config(GcConfig {
        poison: Poison::Off,
        ..test_config()
    });
    let roots = ctx.mutate(|mc| {
        let roots = root_blobs(mc, 10);
        for _ in 0..30 {
            let _ = mc.alloc(Blob([2; 120]));
        }
        roots
    });
    assert_eq!(ctx.allowance.charged(), 40 * blob);
    ctx.collect_compacting();
    assert_eq!(ctx.pacer.borrow().live(), 10 * blob);
    assert_eq!(ctx.allowance.charged(), 0);
    assert_eq!(ctx.allowance.limit(), ctx.pacer.borrow().allowance());
    drop(roots);
}

/// An `EveryBytes` trigger fixes the threshold, and collections no
/// longer replace it with the heap limit rule's.
#[test]
fn an_explicit_threshold_disables_the_rule() {
    let leaf = leaf_bytes();
    let mut ctx = GcContext::with_config(test_config());
    ctx.set_collect_trigger(every_bytes(4 * leaf));
    for _ in 0..3 {
        ctx.mutate(|mc| {
            for i in 0..3 {
                let _ = mc.alloc(Leaf(i));
            }
            assert!(!mc.collect_requested(), "below the threshold");
            let _ = mc.alloc(Leaf(3));
            assert!(mc.collect_requested(), "the threshold reached");
        });
        assert!(ctx.safepoint());
        assert_eq!(ctx.allowance.limit(), 4 * leaf);
    }
}

/// A `Never` trigger never requests a collection, across explicit
/// ones, though the heap grows past any limit the rule would set.
#[test]
fn a_never_trigger_disables_collection() {
    /// 16 KiB, so the heap passes the limit in a hundred-odd allocations.
    #[allow(dead_code, reason = "only its size matters")]
    struct Chunk([u64; 2048]);
    // SAFETY: contains no `Gc`.
    unsafe impl Trace for Chunk {
        fn trace(&self, _: &mut Tracer<'_>) {}
    }
    impl Finalize for Chunk {}

    let mut ctx = GcContext::with_config(test_config());
    ctx.set_collect_trigger(CollectTrigger::Never);
    for round in 0..2 {
        ctx.mutate(|mc| {
            while ctx.allowance.charged() < 2 * HEAP_LIMIT_FLOOR {
                let _ = mc.alloc(Chunk([0; 2048]));
            }
            assert!(!mc.collect_requested(), "round {round}");
        });
        ctx.collect_compacting();
    }
    assert_eq!(ctx.collections(), 2, "explicit collections still run");
}

/// `CollectorRule` restores the heap limit rule a fixed trigger replaced,
/// and the rule keeps deciding at the next collection.
#[test]
fn the_collector_rule_restores_the_heap_limit() {
    // Poisoned dead objects stay allocated and count as live.
    let mut ctx = GcContext::with_config(GcConfig {
        poison: Poison::Off,
        ..test_config()
    });
    let live = ctx.mutate(|mc| root_blobs(mc, 800));
    ctx.collect_compacting();
    let rule = ctx.allowance.limit();
    assert_ne!(
        rule, HEAP_LIMIT_FLOOR,
        "precondition: with live data the rule is not the floor"
    );
    ctx.set_collect_trigger(every_bytes(4 * leaf_bytes()));
    assert_eq!(ctx.allowance.limit(), 4 * leaf_bytes());
    ctx.set_collect_trigger(CollectTrigger::CollectorRule);
    assert_eq!(ctx.allowance.limit(), rule, "the rule's allowance restored");
    drop(live);
    // `immix` counts the blocks it keeps as live, so its rule never sees
    // an empty heap.
    #[cfg(not(feature = "immix"))]
    {
        ctx.collect_compacting();
        assert_eq!(
            ctx.allowance.limit(),
            HEAP_LIMIT_FLOOR,
            "with nothing live the rule's next allowance is the floor"
        );
    }
}

/// After a collection the allowance is the heap limit less the live bytes,
/// and the limit is the square-root rule applied to what the snapshot
/// reports.
#[cfg(feature = "std")]
#[test]
fn the_heap_limit_follows_the_measured_rates() {
    let mut ctx = GcContext::with_config(test_config());
    // A small `c`, so the headroom is past `E_min` and the rule decides it.
    let tuning = Tuning::new(1e-4).unwrap();
    ctx.set_heap_limit_tuning(tuning);
    let roots = ctx.mutate(|mc| {
        let roots = root_blobs(mc, 200);
        for _ in 0..2000 {
            let _ = mc.alloc(Blob([2; 120]));
        }
        roots
    });
    ctx.collect_compacting();
    let p = ctx.pacing();
    assert!(p.allocation_rate > 0.0 && p.collection_speed > 0.0);
    // The square-root rule, in the pacer's operation order; past `E_min` and
    // the floor.
    let headroom = (p.live_bytes as f64 * crate::collectors::membalancer::MIB * p.allocation_rate
        / (tuning.get() * p.collection_speed))
        .sqrt() as usize;
    assert!(headroom > MIN_HEADROOM, "{p:?}");
    assert_eq!(p.limit_bytes, p.live_bytes + headroom);
    assert_eq!(ctx.allowance.limit(), p.limit_bytes - p.live_bytes);
    drop(roots);
}

/// Without `std`, the heap limit is twice the live bytes, at least the
/// floor.
///
/// Not on `immix`.
#[cfg(not(any(feature = "std", feature = "immix")))]
#[test]
fn without_std_the_heap_limit_doubles_the_live_bytes() {
    let mut ctx = GcContext::with_config(test_config());
    let roots = ctx.mutate(|mc| root_blobs(mc, 800));
    ctx.collect_compacting();
    let live = ctx.pacer.borrow().live();
    assert!(
        2 * live > HEAP_LIMIT_FLOOR,
        "{live} live bytes reach past the floor"
    );
    assert_eq!(ctx.allowance.limit(), live);
    drop(roots);
    ctx.collect_compacting();
    assert_eq!(ctx.pacer.borrow().live(), 0);
    assert_eq!(ctx.allowance.limit(), HEAP_LIMIT_FLOOR);
}
