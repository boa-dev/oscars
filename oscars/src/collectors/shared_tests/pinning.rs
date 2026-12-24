// Shared collector tests: objects a moving collection must leave in
// place. They run on non-moving heaps too. See `fixtures.rs`.

use super::*;

/// Leaves each scatter below allocates, one in 32 kept: two scatters span
/// two of sticky's 32 KiB blocks, and evacuation needs more than one sparse
/// block.
const SCATTER: u32 = 640;

/// Rooted leaves in pools of their own, reported to no one as pinned: what
/// a moving collection moves while the objects under test stay put.
fn unpinned_decoys(mc: MutationContext<'_>) -> Vec<(u32, PersistentRoot<LeafFamily>)> {
    scattered_leaves(mc, SCATTER, 32)
        .into_iter()
        .map(|(i, gc)| (i, mc.root_persistent::<LeafFamily>(gc)))
        .collect()
}

/// `Node`'s hand-written `Trace` does not opt into relocation, so whatever it
/// points at must stay put. Weak handles track the true address, so each
/// node reached through the chain must sit exactly where its weak says.
#[test]
fn non_relocatable_edges_pin_their_targets() {
    let mut ctx = GcContext::with_config(moving_config());
    let (root, weaks, decoys) = ctx.mutate(|mc| {
        let decoys = unpinned_decoys(mc);
        let mut weaks = Vec::new();
        let mut head: Option<Gc<'_, Node<'_>>> = None;
        for tag in 0..48u32 {
            for _ in 0..15 {
                mc.alloc(Node {
                    tag,
                    next: GcRefCell::new(None),
                });
            }
            let node = mc.alloc(Node {
                tag,
                next: GcRefCell::new(head),
            });
            weaks.push(mc.downgrade_persistent::<NodeFamily>(node));
            head = Some(node);
        }
        (
            mc.root_persistent::<NodeFamily>(head.unwrap()),
            weaks,
            decoys,
        )
    });
    ctx.collect_compacting();
    assert_evacuated_around_pins(&ctx);

    ctx.mutate(|mc| {
        let mut node = Some(root.fetch(&mc));
        for weak in weaks.iter().rev() {
            let n = node.expect("chain intact");
            let tracked = weak.upgrade(&mc).expect("reachable node is alive");
            assert_eq!(
                addr_of(n),
                addr_of(tracked),
                "node {} moved under a pinning edge",
                n.tag
            );
            node = *n.next.borrow();
        }
        for (i, root) in &decoys {
            assert_eq!(root.fetch(&mc).0, *i, "a decoy's root reads its own leaf");
        }
    });
}

/// An object found only through a conservative word cannot move: the word
/// holding its address is opaque to the collector.
#[test]
fn conservatively_found_objects_stay_put() {
    struct Opaque(usize);
    // SAFETY: reports its only reference conservatively.
    unsafe impl Trace for Opaque {
        fn trace(&self, tracer: &mut Tracer<'_>) {
            tracer.visit_conservative_word(self.0);
        }
    }
    impl Finalize for Opaque {}
    enum OpaqueFamily {}
    impl Rootable for OpaqueFamily {
        type Branded<'gc> = Opaque;
    }

    let mut ctx = GcContext::with_config(moving_config());
    let (holder, weak, keep) = ctx.mutate(|mc| {
        let mut keep = Vec::new();
        let mut target = None;
        for i in 0..1600u32 {
            let leaf = mc.alloc(Leaf(i));
            if i % 64 == 0 {
                keep.push(mc.root_persistent::<LeafFamily>(leaf));
            }
            if i == 801 {
                target = Some(leaf);
            }
        }
        let target = target.unwrap();
        let holder = mc.root_persistent::<OpaqueFamily>(mc.alloc(Opaque(addr_of(target))));
        (holder, mc.downgrade_persistent::<LeafFamily>(target), keep)
    });
    ctx.collect_compacting();
    assert_evacuated_around_pins(&ctx);

    ctx.mutate(|mc| {
        let target = weak.upgrade(&mc).expect("conservatively rooted");
        assert_eq!(addr_of(target), holder.fetch(&mc).0, "pinned object moved");
        assert_eq!(target.0, 801);
    });
    drop(keep);
}

/// A handle to an unsized type cannot be rewritten (its metadata cannot be
/// rebuilt for a new address), so its target is pinned.
#[test]
fn unsized_handles_pin_their_targets() {
    trait Tagged {
        fn tag(&self) -> u32;
    }
    impl Tagged for Leaf {
        fn tag(&self) -> u32 {
            self.0
        }
    }
    #[derive(DTrace, DFinalize)]
    struct HoldsDyn<'gc> {
        target: Gc<'gc, dyn Tagged>,
    }
    enum HoldsDynFamily {}
    impl Rootable for HoldsDynFamily {
        type Branded<'gc> = HoldsDyn<'gc>;
    }

    let mut ctx = GcContext::with_config(moving_config());
    let (holder, weak, keep) = ctx.mutate(|mc| {
        let mut keep = Vec::new();
        let mut target = None;
        for i in 0..1600u32 {
            let leaf = mc.alloc(Leaf(i));
            if i % 64 == 0 {
                keep.push(mc.root_persistent::<LeafFamily>(leaf));
            }
            if i == 801 {
                target = Some(leaf);
            }
        }
        let target = target.unwrap();
        let target_dyn = unsize!(target => dyn Tagged);
        let holder =
            mc.root_persistent::<HoldsDynFamily>(mc.alloc(HoldsDyn { target: target_dyn }));
        (holder, mc.downgrade_persistent::<LeafFamily>(target), keep)
    });
    ctx.collect_compacting();
    assert_evacuated_around_pins(&ctx);

    ctx.mutate(|mc| {
        let held = holder.fetch(&mc).target;
        let tracked = weak.upgrade(&mc).expect("held object is alive");
        assert_eq!(addr_of(held), addr_of(tracked));
        assert_eq!(held.tag(), 801);
    });
    drop(keep);
}

/// Roots reported inside a pin scope stay put, so an embedder that cannot
/// rewrite a root can still use the compacting safepoint.
#[test]
fn compacting_safepoint_leaves_pinned_roots_in_place() {
    let ctx = GcContext::with_config(moving_config());
    ctx.mutate(|mc| {
        let decoys = unpinned_decoys(mc);
        let held = scattered_leaves(mc, SCATTER, 32);
        let weaks: Vec<_> = held.iter().map(|&(_, gc)| mc.downgrade(gc)).collect();
        // SAFETY: every live handle is in `held`, reported pinned, or a
        // decoy's root.
        unsafe {
            ctx.collect_at_safepoint_compacting(&mut (), |tracer| {
                for (_, gc) in &held {
                    tracer.visit(gc);
                }
            });
        }
        assert_evacuated_around_pins(&ctx);
        for ((i, gc), weak) in held.iter().zip(&weaks) {
            let tracked = weak.upgrade(&mc).expect("pinned root is alive");
            assert_eq!(addr_of(*gc), addr_of(tracked), "pinned root moved");
            assert_eq!(gc.0, *i);
        }
        for (i, root) in &decoys {
            assert_eq!(root.fetch(&mc).0, *i, "a decoy's root reads its own leaf");
        }
    });
}

/// A value held outside the heap stays alive and in place when its edges,
/// pushed onto an `EdgeStack`, are reported with `visit_edge_stack`: a `Gc`,
/// a `TracedRef`'s referent and a conservative word alike.
#[test]
fn collected_edges_root_and_pin_their_targets() {
    struct Held<'gc> {
        leaves: Vec<(u32, Gc<'gc, Leaf>)>,
        traced: TracedRef<Leaf>,
        word: usize,
    }
    // SAFETY: reports every edge it holds; nothing is relocated.
    unsafe impl Trace for Held<'_> {
        fn trace(&self, tracer: &mut Tracer<'_>) {
            self.leaves.trace(tracer);
            tracer.visit_traced(&self.traced);
            tracer.visit_conservative_word(self.word);
        }
    }

    let ctx = GcContext::with_config(moving_config());
    ctx.mutate(|mc| {
        let decoys = unpinned_decoys(mc);
        let mut leaves = scattered_leaves(mc, SCATTER, 32);
        let (traced_tag, traced) = leaves.pop().expect("a leaf");
        let (word_tag, word) = leaves.pop().expect("a leaf");
        let held = Held {
            leaves,
            traced: mc.traced_ref(traced),
            word: addr_of(word),
        };
        let mut all = held.leaves.clone();
        all.extend([(traced_tag, traced), (word_tag, word)]);
        let weaks: Vec<_> = all.iter().map(|&(_, gc)| mc.downgrade(gc)).collect();
        let mut edges = EdgeStack::new(&mc);
        edges.push(&mc, &held);
        assert_eq!(edges.len(), all.len());
        // SAFETY: every live handle is in `held`, whose edges, pushed just
        // above, are reported, or a decoy's root.
        unsafe {
            ctx.collect_at_safepoint_compacting(&mut (), |tracer| {
                tracer.visit_edge_stack(&edges);
            });
        }
        assert_evacuated_around_pins(&ctx);
        for ((i, gc), weak) in all.iter().zip(&weaks) {
            let tracked = weak.upgrade(&mc).expect("held object is alive");
            assert_eq!(addr_of(*gc), addr_of(tracked), "held object moved");
            assert_eq!(gc.0, *i);
        }
        for (i, root) in &decoys {
            assert_eq!(root.fetch(&mc).0, *i, "a decoy's root reads its own leaf");
        }
    });
}

#[test]
#[should_panic(expected = "edge stack used in a different GcContext")]
fn pushing_onto_another_contexts_edge_stack_panics() {
    let a = GcContext::with_config(test_config());
    let b = GcContext::with_config(test_config());
    let mut edges = a.mutate(|mc| EdgeStack::new(&mc));
    b.mutate(|mc| edges.push(&mc, &mc.alloc(Leaf(1))));
}

/// Visited by a push, not a collection: a panic out of a collection aborts.
/// Every sink that knows its context runs the same check.
#[test]
#[should_panic(expected = "edge stack used in a different GcContext")]
fn visiting_another_contexts_edge_stack_panics() {
    struct Reports<'a>(&'a EdgeStack);
    // SAFETY: reports only the stack's edges.
    unsafe impl Trace for Reports<'_> {
        fn trace(&self, tracer: &mut Tracer<'_>) {
            // SAFETY: the stack is empty.
            unsafe { tracer.visit_edge_stack(self.0) };
        }
    }

    let a = GcContext::with_config(test_config());
    let b = GcContext::with_config(test_config());
    let foreign = a.mutate(|mc| EdgeStack::new(&mc));
    b.mutate(|mc| EdgeStack::new(&mc).push(&mc, &Reports(&foreign)));
}
