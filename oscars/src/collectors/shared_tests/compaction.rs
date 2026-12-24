// Shared collector tests that need a moving heap. See `fixtures.rs`.

use super::*;
use core::ptr::NonNull;

/// Reads the `Leaf` at an address a root returned.
fn leaf_at<P>(ptr: NonNull<P>) -> u32 {
    // SAFETY: every handle these tests read names a live `Leaf`.
    unsafe { Gc::<Leaf>::from_erased_raw(ptr.cast()) }.0
}

/// `(value, root, address)` for every leaf of [`scattered_leaves`].
fn scattered_roots(ctx: &GcContext) -> Vec<(u32, RootHandle, usize)> {
    ctx.mutate(|mc| {
        scattered_leaves(mc, 1600, 16)
            .into_iter()
            .map(|(i, gc)| (i, mc.root_erased(gc), addr_of(gc)))
            .collect()
    })
}

/// Survivors one in `SPARSE` leaves, each pool nearly empty: compaction
/// gathers them into one pool and releases the rest, and every root still
/// names its object, where its weak handle says, and reads its own value.
#[test]
fn sparse_survivors_are_compacted() {
    // Enough to span two of sticky's 32 KiB blocks and many 4 KiB windowed
    // pools; the precondition below checks the spread.
    const LEAVES: u32 = 1_500;
    const SPARSE: u32 = 100;
    // Moved-from slots stay allocated under any poison mode, so no pool
    // would be released.
    let mut ctx = GcContext::with_config(GcConfig {
        poison: Poison::Off,
        ..moving_config()
    });
    let roots: Vec<_> = ctx.mutate(|mc| {
        scattered_leaves(mc, LEAVES, SPARSE)
            .into_iter()
            .map(|(i, gc)| {
                let weak = mc.downgrade_persistent::<LeafFamily>(gc);
                (i, mc.root_persistent::<LeafFamily>(gc), weak)
            })
            .collect()
    });
    let before = ctx.pool_count();
    assert!(
        before > 1,
        "precondition: the survivors must span several pools, not {before}"
    );
    ctx.collect_compacting();
    assert_eq!(ctx.live_count(), roots.len());
    assert_eq!(
        ctx.pool_count(),
        1,
        "{before} sparse pools must compact into one"
    );
    ctx.mutate(|mc| {
        for (i, root, weak) in &roots {
            // Weak handles are rewritten apart from roots. A root left at
            // its old address reads a freed slot, which may still hold
            // its value.
            let tracked = weak.upgrade(&mc).expect("a rooted leaf is alive");
            assert_eq!(addr_of(root.fetch(&mc)), addr_of(tracked), "root {i}");
            assert_eq!(root.fetch(&mc).0, *i);
        }
    });
}

/// Weak handles, `WeakMap` keys and ephemeron values all follow an object
/// that moved.
#[test]
fn weak_references_follow_moved_objects() {
    type Map<'gc> = WeakMap<'gc, Leaf, Gc<'gc, Leaf>>;
    enum MapFamily {}
    impl Rootable for MapFamily {
        type Branded<'gc> = Map<'gc>;
    }

    let mut ctx = GcContext::with_config(moving_config());
    let (map, keys, weaks, key_addrs) = ctx.mutate(|mc| {
        let map = mc.alloc(Map::new());
        let (mut keys, mut weaks, mut addrs) = (Vec::new(), Vec::new(), Vec::new());
        for (i, leaf) in scattered_leaves(mc, 1600, 16) {
            map.write().insert(&mc, leaf, mc.alloc(Leaf(i + 1_000_000)));
            weaks.push(mc.downgrade_persistent::<LeafFamily>(leaf));
            addrs.push(addr_of(leaf));
            keys.push(mc.root_persistent::<LeafFamily>(leaf));
        }
        (mc.root_persistent::<MapFamily>(map), keys, weaks, addrs)
    });
    ctx.collect_compacting();

    ctx.mutate(|mc| {
        let map = map.fetch(&mc);
        let mut moved = 0;
        for ((key, weak), before) in keys.iter().zip(&weaks).zip(&key_addrs) {
            let key = key.fetch(&mc);
            moved += usize::from(addr_of(key) != *before);
            let via_weak = weak.upgrade(&mc).expect("rooted key is alive");
            assert_eq!(addr_of(via_weak), addr_of(key), "weak entry not retargeted");
            let value = map.get(&mc, key).expect("entry survives its key moving");
            assert_eq!(value.0, key.0 + 1_000_000, "ephemeron value rewritten");
        }
        assert!(moved > 0, "fixture should force keys to move");
    });
}

/// Embedder roots held in Rust locals are rewritten in place when their
/// objects move.
#[test]
fn compacting_safepoint_rewrites_embedder_roots() {
    // Moved-from slots stay allocated under any poison mode, so no pool
    // would be released.
    let ctx = GcContext::with_config(GcConfig {
        poison: Poison::Off,
        ..moving_config()
    });
    ctx.mutate(|mc| {
        // The embedder's own root slots.
        let mut slots = scattered_leaves(mc, 1600, 32);
        let before: Vec<usize> = slots.iter().map(|&(_, gc)| addr_of(gc)).collect();
        let pools_before = ctx.pool_count();
        // SAFETY: every live handle is in `slots`, traced and rewritten.
        unsafe {
            ctx.collect_at_safepoint_compacting(&mut slots, |_| {});
        }
        assert!(
            ctx.pool_count() < pools_before,
            "safepoint compaction released pools"
        );
        let moved = slots
            .iter()
            .zip(&before)
            .filter(|((_, gc), b)| addr_of(*gc) != **b)
            .count();
        assert!(moved > 0, "fixture should force roots to move");
        for (i, gc) in &slots {
            assert_eq!(gc.0, *i, "rewritten root reads its own object");
        }
    });
}

#[test]
fn pinned_root_entries_are_not_moved() {
    let mut ctx = GcContext::with_config(moving_config());
    let roots = scattered_roots(&ctx);
    let (_, pinned, pinned_before) = &roots[0];
    let pin = pinned.pin();
    drop(pinned.pin());
    assert!(pinned.is_pinned(), "guards nest");
    assert_eq!(ctx.pinned_root_count(), 1);
    ctx.collect_compacting();

    assert_eq!(
        pinned.get().addr().get(),
        *pinned_before,
        "pinned entry moved"
    );
    assert_eq!(leaf_at(pinned.get()), 0);
    let moved = roots[1..]
        .iter()
        .filter(|(_, root, before)| root.get().addr().get() != *before)
        .count();
    assert!(moved > 0, "unpinned roots should still move");
    drop(pin);
    assert!(!pinned.is_pinned());
    assert_eq!(ctx.pinned_root_count(), 0);
    ctx.collect_compacting();
    for (i, root, _) in &roots {
        assert_eq!(leaf_at(root.get()), *i);
    }
}

/// A typed root reads back its own object through every accessor after
/// compaction moved it.
#[test]
fn typed_roots_follow_their_objects() {
    let ctx = GcContext::with_config(moving_config());
    // SAFETY: `ctx` stays put and outlives the window, which collects
    // only at the safepoint below.
    let mc = ctx.mutate(|mc| unsafe { mc.detach() });
    let roots: Vec<(u32, Root<'static, Leaf>, usize)> = scattered_leaves(mc, 1600, 16)
        .into_iter()
        .map(|(i, gc)| (i, mc.root(gc), addr_of(gc)))
        .collect();
    // SAFETY: every live handle is in a root.
    unsafe { ctx.collect_at_safepoint_compacting(&mut (), |_| {}) };
    let moved = roots
        .iter()
        .filter(|(_, root, before)| addr_of(root.get()) != *before)
        .count();
    assert!(moved > 0, "fixture should force roots to move");
    for (i, root, _) in &roots {
        let leaf: Gc<'static, Leaf> = root.get_detached();
        assert_eq!((root.get().0, root.get_in(&mc).0, leaf.0), (*i, *i, *i));
        assert_eq!(root.clone().erase().get(), root.as_handle().get());
    }
}

/// The handle `with_pinned` gives stays valid across a compacting
/// collection inside the call, while unpinned roots move.
#[test]
fn pinned_typed_root_survives_compaction() {
    let ctx = GcContext::with_config(moving_config());
    ctx.mutate(|mc| {
        let roots: Vec<(u32, Root<'_, Leaf>, usize)> = scattered_leaves(mc, 1600, 16)
            .into_iter()
            .map(|(i, gc)| (i, mc.root(gc), addr_of(gc)))
            .collect();
        let (_, pinned, before) = &roots[0];
        pinned.with_pinned(|leaf| {
            // SAFETY: every live handle is in a root; `leaf`'s is pinned.
            unsafe { ctx.collect_at_safepoint_compacting(&mut (), |_| {}) };
            assert_eq!(addr_of(pinned.get()), *before, "pinned object moved");
            assert_eq!(addr_of(leaf), *before);
            assert_eq!(leaf.0, 0);
        });
        assert!(!pinned.as_handle().is_pinned());
        let moved = roots[1..]
            .iter()
            .filter(|(_, root, before)| addr_of(root.get()) != *before)
            .count();
        assert!(moved > 0, "unpinned roots should still move");
    });
}

/// Traced from an owner that does not relocate its edges, yet its
/// targets still move: the weak table is rewritten, and a traced
/// reference never pins.
#[test]
fn traced_refs_follow_moved_targets() {
    let mut ctx = GcContext::with_config(moving_config());
    let (owner_root, expected) = ctx.mutate(|mc| {
        let (mut refs, mut expected) = (Vec::new(), Vec::new());
        for (i, leaf) in scattered_leaves(mc, 1600, 16) {
            refs.push(mc.traced_ref(leaf));
            expected.push((i, addr_of(leaf)));
        }
        (
            mc.root_persistent::<OwnerFamily<Leaf>>(mc.alloc(owner(refs))),
            expected,
        )
    });
    ctx.collect_compacting();

    ctx.mutate(|mc| {
        let owner = owner_root.fetch(&mc);
        let refs = owner.refs.borrow();
        let mut moved = 0;
        for (traced, (i, before)) in refs.iter().zip(&expected) {
            let leaf = traced.get_in(&mc).expect("a traced target is alive");
            moved += usize::from(addr_of(leaf) != *before);
            assert_eq!(leaf.0, *i, "a relocated entry reads its own object");
        }
        assert!(moved > 0, "traced targets should move");
    });
}

#[test]
fn root_entries_are_rewritten_by_compaction() {
    let mut ctx = GcContext::with_config(moving_config());
    let roots = scattered_roots(&ctx);
    ctx.collect_compacting();

    let mut moved = 0;
    for (i, root, before) in &roots {
        // Context-free: the read needs no window.
        let now = root.get();
        moved += usize::from(now.addr().get() != *before);
        assert_eq!(leaf_at(now), *i, "a rewritten entry reads its own object");
    }
    assert!(moved > 0, "fixture should force roots to move");
    ctx.mutate(|mc| {
        for (i, root, _) in &roots {
            assert_eq!(leaf_at(root.get_in(&mc)), *i);
        }
    });
}

/// A derived (relocatable) linked list scattered among garbage is moved and
/// every edge rewritten: the chain reads back intact from new addresses.
#[test]
fn compaction_rewrites_heap_edges() {
    #[derive(DTrace, DFinalize)]
    struct Link<'gc> {
        tag: u32,
        next: GcRefCell<Option<Gc<'gc, Link<'gc>>>>,
    }
    enum LinkFamily {}
    impl Rootable for LinkFamily {
        type Branded<'gc> = Link<'gc>;
    }

    const CHAINS: usize = 16;
    // Enough to span two of sticky's 32 KiB blocks.
    const LENGTH: u32 = 64;
    // Moved-from slots stay allocated under any poison mode, so no pool
    // would be released. An edge left at its old address reads a freed
    // slot that may still hold its link, so the verifier checks the edges.
    let mut ctx = GcContext::with_config(GcConfig {
        poison: Poison::Off,
        verify_heap: true,
        ..moving_config()
    });
    // The chains are built interleaved and only the first survives, so
    // every pool is one `CHAINS`-th live.
    let (root, head_before, identity) = ctx.mutate(|mc| {
        let mut heads: Vec<Option<Gc<'_, Link<'_>>>> = (0..CHAINS).map(|_| None).collect();
        for tag in 0..LENGTH {
            for head in &mut heads {
                *head = Some(mc.alloc(Link {
                    tag,
                    next: GcRefCell::new(*head),
                }));
            }
        }
        let head = heads[0].unwrap();
        (
            mc.root_persistent::<LinkFamily>(head),
            addr_of(head),
            head.identity(),
        )
    });
    let before = ctx.pool_count();
    assert!(
        before > 1,
        "precondition: the chains must span several pools, not {before}"
    );
    ctx.collect_compacting();

    // Twice the live share, for the pools' partly filled ends.
    let bound = before.div_ceil(CHAINS / 2);
    assert!(
        ctx.pool_count() <= bound,
        "{before} pools should compact to at most {bound}, not {}",
        ctx.pool_count()
    );
    ctx.mutate(|mc| {
        let head = root.fetch(&mc);
        assert_ne!(addr_of(head), head_before, "the head should have moved");
        assert_eq!(head.identity(), identity, "identity survives the move");
        let mut node = Some(head);
        let mut expected = LENGTH;
        while let Some(n) = node {
            expected -= 1;
            assert_eq!(n.tag, expected);
            node = *n.next.borrow();
        }
        assert_eq!(expected, 0, "the whole chain is reachable");
    });
}
