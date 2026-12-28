// `windowed`-only tests: allocation, slot reuse and pause stats.

use super::*;

/// A value larger than `mempool3`'s largest size class (64 KiB) becomes a
/// large object.
#[test]
fn values_larger_than_a_slab_allocate() {
    struct Big(Rc<Cell<u32>>, [u8; 70_000]);
    // SAFETY: contains no `Gc`.
    unsafe impl Trace for Big {
        fn trace(&self, _: &mut Tracer<'_>) {}
    }
    impl Finalize for Big {}
    impl Drop for Big {
        fn drop(&mut self) {
            self.0.set(self.0.get() + 1);
        }
    }
    enum BigFamily {}
    impl Rootable for BigFamily {
        type Branded<'gc> = Big;
    }

    let drops = Rc::new(Cell::new(0));
    let mut ctx = GcContext::with_config(test_config());
    let root = ctx.mutate(|mc| {
        mc.root_persistent::<BigFamily>(mc.alloc(Big(Rc::clone(&drops), [7; 70_000])))
    });
    ctx.collect_compacting();
    ctx.mutate(|mc| assert_eq!(root.fetch(&mc).1[69_999], 7));
    drop(root);
    ctx.collect_compacting();
    assert_eq!(drops.get(), 1);
}

/// A value `try_alloc` could not place is dropped once the heap is no
/// longer borrowed, so its `Drop` may use the context.
#[test]
fn a_failed_allocation_drops_its_value_outside_the_heap_borrow() {
    struct Reenters(MutationContext<'static>, Rc<Cell<bool>>);
    // SAFETY: contains no `Gc`.
    unsafe impl Trace for Reenters {
        fn trace(&self, _: &mut Tracer<'_>) {}
    }
    impl Finalize for Reenters {}
    impl Drop for Reenters {
        fn drop(&mut self) {
            let _ = self.0.alloc(Leaf(0));
            self.1.set(true);
        }
    }

    let dropped = Rc::new(Cell::new(false));
    // SAFETY: no handle outlives the context.
    let ctx = unsafe { DetachedContext::with_config(test_config()) };
    heap::fail_next_alloc();
    let result = ctx.mc().try_alloc(Reenters(*ctx.mc(), Rc::clone(&dropped)));
    assert!(result.is_err());
    assert!(dropped.get());
}

/// Slots freed among survivors take the next allocations: a second wave
/// that fits in them opens no pool.
#[test]
fn freed_slots_are_reused() {
    /// Leaves in the first wave, one in `SPARSE` of them kept: five 4 KiB
    /// pools, each with survivors.
    const LEAVES: u32 = 640;
    const SPARSE: u32 = 64;
    /// Leaves in the second wave: fewer than the first freed, more than a
    /// pool holds.
    const WAVE: u32 = 320;
    // Poisoned dead slots stay allocated, so none would be free to reuse.
    let ctx = GcContext::with_config(GcConfig {
        poison: Poison::Off,
        page_size: SMALL_PAGE,
        ..test_config()
    });
    assert!(
        WAVE as usize * leaf_bytes() > SMALL_PAGE.get(),
        "precondition: without reuse the second wave would open a pool"
    );
    // One survivor in `SPARSE` keeps every pool from being released.
    let roots: Vec<_> = ctx.mutate(|mc| {
        scattered_leaves(mc, LEAVES, SPARSE)
            .into_iter()
            .map(|(i, gc)| (i, mc.root_persistent::<LeafFamily>(gc)))
            .collect()
    });
    // Non-moving, so the survivors stay scattered.
    // SAFETY: every live handle is in the root table.
    unsafe { ctx.collect_at_safepoint(|_| {}) };
    let pools = ctx.pool_count();
    ctx.mutate(|mc| {
        for i in 0..WAVE {
            let _ = mc.alloc(Leaf(i));
        }
    });
    assert_eq!(ctx.pool_count(), pools, "the second wave grew the heap");
    ctx.mutate(|mc| {
        for (i, root) in &roots {
            assert_eq!(root.fetch(&mc).0, *i);
        }
    });
}

/// Each collection's pause is recorded under its kind: `collect` compacts,
/// `collect_at_safepoint` never moves.
#[test]
fn pauses_are_recorded_per_kind() {
    let mut ctx = GcContext::with_config(test_config());
    ctx.collect_compacting();
    ctx.collect_compacting();
    // SAFETY: no handle is live outside the root table.
    unsafe { ctx.collect_at_safepoint(|_| {}) };
    let stats = ctx.gc_stats();
    assert_eq!((stats.compacting.count(), stats.non_moving.count()), (2, 1));
}
