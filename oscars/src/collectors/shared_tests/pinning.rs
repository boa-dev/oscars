// Shared collector tests: objects found through conservative words and
// edge stacks. See `fixtures.rs`.

use super::*;

/// An object found only through a conservative word stays alive and in
/// place.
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

    let mut ctx = GcContext::with_config(GcConfig {
        page_size: SMALL_PAGE,
        ..test_config()
    });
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
    ctx.collect();

    ctx.mutate(|mc| {
        let target = weak.upgrade(&mc).expect("conservatively rooted");
        assert_eq!(addr_of(target), holder.fetch(&mc).0, "pinned object moved");
        assert_eq!(target.0, 801);
    });
    drop(keep);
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
    // SAFETY: reports every edge it holds.
    unsafe impl Trace for Held<'_> {
        fn trace(&self, tracer: &mut Tracer<'_>) {
            self.leaves.trace(tracer);
            tracer.visit_traced(&self.traced);
            tracer.visit_conservative_word(self.word);
        }
    }

    let ctx = GcContext::with_config(GcConfig {
        page_size: SMALL_PAGE,
        ..test_config()
    });
    ctx.mutate(|mc| {
        let mut leaves = scattered_leaves(mc, 1600, 32);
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
        // above, are reported.
        unsafe {
            ctx.collect_at_safepoint(|tracer| {
                tracer.visit_edge_stack(&edges);
            });
        }
        for ((i, gc), weak) in all.iter().zip(&weaks) {
            let tracked = weak.upgrade(&mc).expect("held object is alive");
            assert_eq!(addr_of(*gc), addr_of(tracked), "held object moved");
            assert_eq!(gc.0, *i);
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
