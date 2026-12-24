// Shared collector tests: weak references, conservative scanning,
// ephemerons, `WeakMap` and `WeakSet`. See `fixtures.rs`.

use super::*;

#[test]
fn weak_does_not_retain_and_reports_death() {
    let mut ctx = GcContext::with_config(test_config());
    let (root, weak_kept, weak_dropped) = ctx.mutate(|mc| {
        let kept = mc.alloc(Leaf(1));
        let dropped = mc.alloc(Leaf(2));
        (
            mc.root_persistent::<LeafFamily>(kept),
            mc.downgrade_persistent::<LeafFamily>(kept),
            mc.downgrade_persistent::<LeafFamily>(dropped),
        )
    });

    ctx.mutate(|mc| {
        assert!(weak_kept.is_alive(&mc));
        assert!(weak_dropped.is_alive(&mc));
    });

    ctx.collect_compacting();

    ctx.mutate(|mc| {
        assert!(
            weak_kept.upgrade(&mc).is_some(),
            "rooted object still alive"
        );
        assert!(
            weak_dropped.upgrade(&mc).is_none(),
            "weak must not have retained the unrooted object"
        );
    });
    drop(root);
}

#[test]
fn weak_is_not_fooled_by_weak_table_index_reuse() {
    // The weak table hands out indices from a free list. Without a
    // generation stamp, a dead `Weak`'s index gets reassigned to an
    // unrelated object and the stale handle upgrades to it: an ABA bug.
    let mut ctx = GcContext::with_config(test_config());
    let dead = ctx.mutate(|mc| mc.downgrade_persistent::<LeafFamily>(mc.alloc(Leaf(1))));
    ctx.collect_compacting();

    // Force the freed weak-table slot to be reissued, by downgrading.
    let fresh = ctx.mutate(|mc| {
        let mut last = None;
        for i in 0..64 {
            last = Some(mc.downgrade_persistent::<LeafFamily>(mc.alloc(Leaf(100 + i))));
        }
        last.expect("allocated")
    });
    let root = ctx.mutate(|mc| mc.root_persistent::<LeafFamily>(mc.alloc(Leaf(7))));

    ctx.mutate(|mc| {
        assert!(
            dead.upgrade(&mc).is_none(),
            "a reused weak-table index must not resurrect a dead weak reference"
        );
        // The fresh handles are unaffected by the stale one.
        assert_eq!(fresh.upgrade(&mc).expect("fresh leaf is unswept").0, 163);
        assert_eq!(root.fetch(&mc).0, 7);
    });
}

/// Two detached windows share the brand `'static`, so a `Weak` of one
/// reaches the other's window. Unchecked, it resolves its key in the wrong
/// weak table and upgrades to that context's object.
#[test]
#[should_panic(expected = "Weak used in a different GcContext")]
fn weak_upgrade_checks_its_context() {
    // SAFETY: no handle outlives its context; the one mixed use panics.
    let a = unsafe { DetachedContext::with_config(test_config()) };
    // SAFETY: as above.
    let b = unsafe { DetachedContext::with_config(test_config()) };
    let weak = a.mc().downgrade(a.mc().alloc(Leaf(1)));
    // B's first weak entry takes the same slot and generation.
    let _ = b.mc().downgrade(b.mc().alloc(Leaf(2)));
    let _ = weak.upgrade(b.mc());
}

#[test]
fn conservative_scan_retains_an_object_reachable_only_from_opaque_memory() {
    // Models an engine's boxed job closure: a `Gc` stored in memory the
    // collector has no `Trace` impl for. The embedder hands the byte range
    // to `visit_conservative` and the object must survive.
    let mut ctx = GcContext::with_config(test_config());

    let (weak, hidden) = ctx.mutate(|mc| {
        let obj = mc.alloc(Leaf(42));
        // Store the handle in a plain, untraced heap allocation.
        let hidden = Box::new(OpaqueWords::new([obj.into_raw().as_ptr() as usize]));
        (mc.downgrade_persistent::<LeafFamily>(obj), hidden)
    });

    // SAFETY: no handle is live outside the `mutate` call.
    unsafe { ctx.collect_at_safepoint(|tracer| tracer.visit_conservative(hidden.bytes())) };

    ctx.mutate(|mc| {
        let obj = weak
            .upgrade(&mc)
            .expect("conservatively scanned handle must survive");
        assert_eq!(obj.0, 42);
    });

    // Without the scan the same object is unreachable and collected.
    ctx.collect_compacting();
    ctx.mutate(|mc| {
        assert!(
            weak.upgrade(&mc).is_none(),
            "object must die once nothing roots it"
        );
    });
    drop(hidden);
}

#[test]
fn conservative_scan_ignores_words_that_are_not_slot_starts() {
    let ctx = GcContext::with_config(test_config());
    let weak = ctx.mutate(|mc| {
        let obj = mc.alloc(Leaf(7));
        mc.downgrade_persistent::<LeafFamily>(obj)
    });

    // An interior pointer and a plausible-looking integer must not retain.
    let addr = ctx.mutate(|mc| weak.upgrade(&mc).map(|o| o.into_raw().as_ptr() as usize));
    let decoys = OpaqueWords::new([addr.expect("unswept leaf") + 1, 0xdead_beef, 0]);

    // SAFETY: no handle is live outside the `mutate` calls.
    unsafe { ctx.collect_at_safepoint(|tracer| tracer.visit_conservative(decoys.bytes())) };

    ctx.mutate(|mc| {
        assert!(
            weak.upgrade(&mc).is_none(),
            "an interior pointer must not retain its object"
        );
    });
}

/// The defining rule: the value is retained **only** because the key is
/// reachable by an independent path.
#[test]
fn ephemeron_value_is_retained_while_the_key_lives() {
    let mut ctx = GcContext::with_config(test_config());
    let (pair_root, _key_root, weak_value) = ctx.mutate(|mc| {
        let key = mc.alloc(Leaf(1));
        let value = mc.alloc(Leaf(2));
        let weak_value = mc.downgrade_persistent::<LeafFamily>(value);
        let eph = mc.alloc_ephemeron(key, value);
        (
            mc.root_persistent::<PairFamily>(mc.alloc(Pair { eph })),
            mc.root_persistent::<LeafFamily>(key), // independent strong path to the key
            weak_value,
        )
    });

    ctx.collect_compacting();
    ctx.collect_compacting();

    ctx.mutate(|mc| {
        let eph = pair_root.fetch(&mc).eph;
        assert!(eph.is_alive(&mc), "key still reachable");
        assert_eq!(eph.value(&mc).expect("value retained").0, 2);
        assert!(weak_value.upgrade(&mc).is_some());
    });
}

/// With the key unreachable, the pair dies even though the ephemeron itself
/// is rooted. A naive `Trace` that marked the value would keep it forever.
#[test]
fn ephemeron_value_dies_with_an_unreachable_key() {
    let mut ctx = GcContext::with_config(test_config());
    let (pair_root, weak_key, weak_value) = ctx.mutate(|mc| {
        let key = mc.alloc(Leaf(1));
        let value = mc.alloc(Leaf(2));
        let eph = mc.alloc_ephemeron(key, value);
        (
            mc.root_persistent::<PairFamily>(mc.alloc(Pair { eph })),
            mc.downgrade_persistent::<LeafFamily>(key),
            mc.downgrade_persistent::<LeafFamily>(value),
        )
    });

    ctx.collect_compacting();

    ctx.mutate(|mc| {
        assert!(!weak_key.is_alive(&mc), "unreferenced key collected");
        assert!(
            weak_value.upgrade(&mc).is_none(),
            "value must die with its key, not be retained by the ephemeron"
        );
        assert!(pair_root.fetch(&mc).eph.value(&mc).is_none());
    });
}

/// Chained ephemerons: `k1 -> v1`, and `v1` is the key of `v1 -> v2`. One
/// pass is not enough; the collector must iterate to a fixpoint, whichever
/// pair it reaches first. `v2` is never found dead on the way, so never
/// finalized.
#[test]
fn ephemeron_chains_reach_a_fixpoint() {
    struct Chain<'gc> {
        head: Gc<'gc, Ephemeron<'gc, Leaf, Gc<'gc, Leaf>>>,
        dependent: Gc<'gc, Ephemeron<'gc, Leaf, Gc<'gc, Tracked>>>,
        /// Registered and traced first.
        dependent_first: bool,
    }
    // SAFETY: visits both edges.
    unsafe impl<'gc> Trace for Chain<'gc> {
        fn trace(&self, v: &mut Tracer<'_>) {
            if self.dependent_first {
                v.visit(&self.dependent);
                v.visit(&self.head);
            } else {
                v.visit(&self.head);
                v.visit(&self.dependent);
            }
        }
    }
    impl Finalize for Chain<'_> {}

    enum ChainFamily {}
    impl Rootable for ChainFamily {
        type Branded<'gc> = Chain<'gc>;
    }
    enum TrackedFamily {}
    impl Rootable for TrackedFamily {
        type Branded<'gc> = Tracked;
    }

    // In one of the two orders the dependent pair is reached while its key,
    // `v1`, is still unmarked.
    for dependent_first in [true, false] {
        take_field_finalizers();
        let mut ctx = GcContext::with_config(test_config());
        let (chain, _k1_root, w_v1, w_v2) = ctx.mutate(|mc| {
            let k1 = mc.alloc(Leaf(1));
            let v1 = mc.alloc(Leaf(2));
            let v2 = mc.alloc(Tracked);
            let (head, dependent) = if dependent_first {
                let dependent = mc.alloc_ephemeron(v1, v2);
                (mc.alloc_ephemeron(k1, v1), dependent)
            } else {
                let head = mc.alloc_ephemeron(k1, v1);
                (head, mc.alloc_ephemeron(v1, v2))
            };
            (
                mc.root_persistent::<ChainFamily>(mc.alloc(Chain {
                    head,
                    dependent,
                    dependent_first,
                })),
                mc.root_persistent::<LeafFamily>(k1),
                mc.downgrade_persistent::<LeafFamily>(v1),
                mc.downgrade_persistent::<TrackedFamily>(v2),
            )
        });

        ctx.collect_compacting();

        assert_eq!(
            take_field_finalizers(),
            0,
            "v2 was found dead; dependent first: {dependent_first}"
        );
        ctx.mutate(|mc| {
            assert!(
                w_v1.is_alive(&mc),
                "v1 retained because k1 is reachable; dependent first: {dependent_first}"
            );
            assert!(
                w_v2.is_alive(&mc),
                "v2 retained because v1 became reachable; dependent first: {dependent_first}"
            );
            let chain = chain.fetch(&mc);
            assert_eq!(chain.head.value(&mc).unwrap().0, 2);
            assert!(chain.dependent.value(&mc).is_some());
        });
    }
}

/// A dead ephemeron is deregistered rather than probed forever.
#[test]
fn dead_ephemerons_are_deregistered() {
    let mut ctx = GcContext::with_config(test_config());
    ctx.mutate(|mc| {
        let key = mc.alloc(Leaf(1));
        let value = mc.alloc(Leaf(2));
        let _ = mc.alloc_ephemeron(key, value);
    });
    assert_eq!(ctx.ephemeron_count(), 1);
    ctx.collect_compacting();
    assert_eq!(ctx.live_count(), 0);
    assert_eq!(ctx.ephemeron_count(), 0, "registry must not grow forever");
}

#[test]
fn weak_map_lookup_and_removal() {
    let mut ctx = GcContext::with_config(test_config());
    let (holder, key_root) = ctx.mutate(|mc| {
        let holder = mc.alloc(MapHolder {
            map: WeakMap::new(),
        });
        let key = mc.alloc(Leaf(1));
        let value = mc.alloc(Leaf(42));
        field!(holder.write(), MapHolder, map).insert(&mc, key, value);
        (
            mc.root_persistent::<MapFamily>(holder),
            mc.root_persistent::<LeafFamily>(key),
        )
    });

    ctx.collect_compacting();

    ctx.mutate(|mc| {
        let h = holder.fetch(&mc);
        let key = key_root.fetch(&mc);
        assert!(h.map.contains_key(&mc, key));
        assert_eq!(h.map.get(&mc, key).unwrap().0, 42, "value survived a cycle");
        assert!(field!(h.write(), MapHolder, map).remove(&mc, key));
        assert!(!h.map.contains_key(&mc, key));
        assert!(h.map.is_empty());
    });
}

/// The point of a `WeakMap`: an entry does not keep its key alive, and the
/// value goes with it.
#[test]
fn weak_map_entry_dies_with_its_key() {
    let mut ctx = GcContext::with_config(test_config());
    let (holder, weak_key, weak_value) = ctx.mutate(|mc| {
        let holder = mc.alloc(MapHolder {
            map: WeakMap::new(),
        });
        let key = mc.alloc(Leaf(1));
        let value = mc.alloc(Leaf(42));
        field!(holder.write(), MapHolder, map).insert(&mc, key, value);
        (
            mc.root_persistent::<MapFamily>(holder),
            mc.downgrade_persistent::<LeafFamily>(key),
            mc.downgrade_persistent::<LeafFamily>(value),
        )
    });

    ctx.collect_compacting();

    ctx.mutate(|mc| {
        assert!(!weak_key.is_alive(&mc), "map must not retain its key");
        assert!(
            weak_value.upgrade(&mc).is_none(),
            "value must die with its key"
        );
        field!(holder.fetch(&mc).write(), MapHolder, map).prune(&mc);
        assert!(holder.fetch(&mc).map.is_empty(), "dead entry pruned");
    });
}

struct SetHolder<'gc> {
    set: WeakSet<'gc, Leaf>,
}
// SAFETY: membership is weak; nothing to visit.
unsafe impl<'gc> Trace for SetHolder<'gc> {
    fn trace(&self, _: &mut Tracer<'_>) {}
}
impl Finalize for SetHolder<'_> {}
enum SetFamily {}
impl Rootable for SetFamily {
    type Branded<'gc> = SetHolder<'gc>;
}

#[test]
fn weak_set_membership_follows_liveness() {
    let mut ctx = GcContext::with_config(test_config());
    let (holder, kept_root, weak_dropped) = ctx.mutate(|mc| {
        let holder = mc.alloc(SetHolder {
            set: WeakSet::new(),
        });
        let kept = mc.alloc(Leaf(1));
        let dropped = mc.alloc(Leaf(2));
        let set = field!(holder.write(), SetHolder, set);
        set.add(&mc, kept);
        set.add(&mc, dropped);
        assert_eq!(holder.set.len(), 2);
        (
            mc.root_persistent::<SetFamily>(holder),
            mc.root_persistent::<LeafFamily>(kept),
            mc.downgrade_persistent::<LeafFamily>(dropped),
        )
    });

    ctx.collect_compacting();

    ctx.mutate(|mc| {
        let h = holder.fetch(&mc);
        let kept = kept_root.fetch(&mc);
        assert!(h.set.contains(&mc, kept), "rooted member retained");
        assert!(weak_dropped.upgrade(&mc).is_none(), "set did not retain");
        let set = field!(h.write(), SetHolder, set);
        set.prune(&mc);
        assert_eq!(h.set.len(), 1, "dead member pruned");
        assert!(set.remove(&mc, kept));
        assert!(h.set.is_empty());
    });
}

/// The ephemeron fixpoint probes each ephemeron once, whatever order the
/// keys of a chain are reached in. Rescanning every ephemeron until nothing
/// changes would cost a pass per link for a chain registered in reverse.
#[test]
fn an_ephemeron_chain_is_marked_with_one_probe_per_ephemeron() {
    // Rescanning would already cost about N²/2 probes here.
    const N: usize = 100;
    for reverse in [false, true] {
        // SAFETY: no handle outlives the context.
        let ctx = unsafe { DetachedContext::with_config(test_config()) };
        let mc = ctx.mc();
        let keys: Vec<Gc<'static, Leaf>> = (0..=N as u32).map(|i| mc.alloc(Leaf(i))).collect();
        let _head = mc.root(keys[0]);
        let mut order: Vec<usize> = (0..N).collect();
        if reverse {
            order.reverse();
        }
        // Each key's ephemeron holds the next key.
        let _ephemerons: Vec<_> = order
            .into_iter()
            .map(|i| mc.root(mc.alloc_ephemeron(keys[i], keys[i + 1])))
            .collect();
        crate::collectors::traced::mark::take_probe_count();
        // SAFETY: every live handle is rooted.
        unsafe { ctx.collect_at_safepoint(|_| {}) };
        let probes = crate::collectors::traced::mark::take_probe_count();
        assert_eq!(probes, N, "reverse: {reverse}");
        assert_eq!(mc.live_count(), 2 * N + 1, "every key is reached");
    }
}

/// A poison mode keeps a freed object allocated; a stale conservative word
/// naming it reaches nothing, so the dropped object is never traced.
#[test]
fn a_conservative_word_naming_a_freed_object_reaches_nothing() {
    thread_local! {
        static TRACED_DROPPED: Cell<bool> = const { Cell::new(false) };
    }
    struct Probe {
        dropped: Cell<bool>,
    }
    // SAFETY: no edges.
    unsafe impl Trace for Probe {
        fn trace(&self, _: &mut Tracer<'_>) {
            if self.dropped.get() {
                TRACED_DROPPED.with(|t| t.set(true));
            }
        }
    }
    impl Finalize for Probe {}
    impl Drop for Probe {
        fn drop(&mut self) {
            self.dropped.set(true);
        }
    }

    let mut ctx = GcContext::with_config(GcConfig {
        poison: Poison::Freed,
        ..test_config()
    });
    let addr = ctx.mutate(|mc| {
        addr_of(mc.alloc(Probe {
            dropped: Cell::new(false),
        }))
    });
    ctx.collect();
    // SAFETY: no handle is live; the word is only a conservative candidate.
    unsafe { ctx.collect_at_safepoint(|tracer| tracer.visit_conservative_word(addr)) };
    assert!(
        !TRACED_DROPPED.with(Cell::get),
        "a dropped object was traced"
    );
}

/// The self-referential entry a strong map cannot express: the value refers
/// back to its own key. Without ephemerons this leaks forever.
#[test]
fn weak_map_tolerates_value_referring_to_key() {
    struct BackRef<'gc> {
        key: GcRefCell<Option<Gc<'gc, Leaf>>>,
    }
    // SAFETY: visits its one edge.
    unsafe impl<'gc> Trace for BackRef<'gc> {
        fn trace(&self, v: &mut Tracer<'_>) {
            self.key.trace(v);
        }
    }
    impl Finalize for BackRef<'_> {}

    struct H<'gc> {
        map: WeakMap<'gc, Leaf, Gc<'gc, BackRef<'gc>>>,
    }
    // SAFETY: forwards to the map.
    unsafe impl<'gc> Trace for H<'gc> {
        fn trace(&self, v: &mut Tracer<'_>) {
            self.map.trace(v);
        }
    }
    impl Finalize for H<'_> {}
    enum HF {}
    impl Rootable for HF {
        type Branded<'gc> = H<'gc>;
    }

    let mut ctx = GcContext::with_config(test_config());
    let (holder, weak_key) = ctx.mutate(|mc| {
        let holder = mc.alloc(H {
            map: WeakMap::new(),
        });
        let key = mc.alloc(Leaf(1));
        let value = mc.alloc(BackRef {
            key: GcRefCell::new(Some(key)),
        });
        field!(holder.write(), H, map).insert(&mc, key, value);
        (
            mc.root_persistent::<HF>(holder),
            mc.downgrade_persistent::<LeafFamily>(key),
        )
    });

    ctx.collect_compacting();

    ctx.mutate(|mc| {
        assert!(
            !weak_key.is_alive(&mc),
            "self-referential entry must still be collectable"
        );
        field!(holder.fetch(&mc).write(), H, map).prune(&mc);
        assert!(holder.fetch(&mc).map.is_empty());
    });
}

/// A live ephemeron whose key died loses its value in the collection that
/// finds the key dead, compacting or not: the value is finalized while the
/// leaf it points at is intact, then dropped, and never finalized again.
/// Boa's `FinalizationRegistry` keeps its ephemerons alive and relies on
/// this.
#[test]
fn dead_key_finalizes_and_drops_the_value_of_a_live_ephemeron() {
    for compacting in [true, false] {
        take_watched();
        let mut ctx = GcContext::with_config(test_config());
        let (eph, key) = ctx.mutate(|mc| {
            let key = mc.alloc(Leaf(1));
            (
                watched_ephemeron(&mc, key, 7),
                mc.downgrade_persistent::<LeafFamily>(key),
            )
        });
        if compacting {
            ctx.collect_compacting();
        } else {
            ctx.collect();
        }
        assert_eq!(
            take_watched(),
            [("finalize", 7), ("drop", 0)],
            "compacting: {compacting}"
        );
        ctx.mutate(|mc| {
            assert!(!key.is_alive(&mc));
            let eph = eph.fetch(&mc);
            assert!(eph.value(&mc).is_none());
            assert!(!eph.has_value(&mc));
        });
        drop(eph);
        ctx.collect();
        assert_eq!(take_watched(), [], "an emptied ephemeron finalizes nothing");
    }
}

/// Nothing in a surviving ephemeron points at what died with its key:
/// neither a moving collection, which relocates the ephemeron, nor the
/// ephemeron's own death reaches the freed leaf. Freed objects stay
/// allocated and poisoned, so a stale edge panics when dereferenced.
#[test]
#[cfg(all(feature = "std", debug_assertions))]
fn dead_key_leaves_no_dangling_edge_in_a_live_ephemeron() {
    for compacting in [true, false] {
        take_watched();
        let mut ctx = GcContext::with_config(GcConfig {
            poison: Poison::Freed,
            verify_heap: true,
            ..test_config()
        });
        let eph = ctx.mutate(|mc| watched_ephemeron(&mc, mc.alloc(Leaf(1)), 7));
        if compacting {
            ctx.collect_compacting();
        } else {
            ctx.collect();
        }
        ctx.collect_compacting();
        drop(eph);
        ctx.collect_compacting();
        assert_eq!(
            take_watched(),
            [("finalize", 7), ("drop", 0)],
            "compacting: {compacting}"
        );
    }
}

/// While the key lives, the value and what it points at stay: no
/// collection finalizes or drops it. The collection that finds the key dead
/// takes the value.
#[test]
fn live_key_keeps_and_traces_the_value() {
    take_watched();
    let mut ctx = GcContext::with_config(test_config());
    let (eph, key, leaf) = ctx.mutate(|mc| {
        let key = mc.alloc(Leaf(1));
        let eph = watched_ephemeron(&mc, key, 7);
        let gc = eph.fetch(&mc);
        let leaf = gc.value(&mc).expect("key alive").leaf;
        (
            eph,
            mc.root_persistent::<LeafFamily>(key),
            mc.downgrade_persistent::<LeafFamily>(leaf),
        )
    });
    ctx.collect_compacting();
    ctx.collect();
    ctx.collect_compacting();
    assert_eq!(take_watched(), [], "a live key's value was finalized");
    ctx.mutate(|mc| {
        let gc = eph.fetch(&mc);
        let value = gc.value(&mc).expect("key alive");
        assert_eq!(value.leaf.0, 7);
        let leaf = leaf.upgrade(&mc).expect("traced through the value");
        assert_eq!(addr_of(leaf), addr_of(value.leaf));
    });
    drop(key);
    ctx.collect();
    assert_eq!(take_watched(), [("finalize", 7), ("drop", 0)]);
}
