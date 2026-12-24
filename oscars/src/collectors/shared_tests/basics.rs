// Shared collector tests: contexts, collection, allocation, the
// derives, `GcRefCell`, `new_cyclic` and safepoints. See `fixtures.rs`.

use super::*;

#[test]
fn contexts_are_independent() {
    let mut a = GcContext::with_config(test_config());
    let mut b = GcContext::with_config(test_config());
    let ra = a.mutate(|mc| mc.root_persistent::<LeafFamily>(mc.alloc(Leaf(1))));
    let rb = b.mutate(|mc| mc.root_persistent::<LeafFamily>(mc.alloc(Leaf(2))));
    a.collect_compacting();
    b.collect_compacting();
    a.mutate(|mc| assert_eq!(ra.fetch(&mc).0, 1));
    b.mutate(|mc| assert_eq!(rb.fetch(&mc).0, 2));
}

#[test]
#[should_panic(expected = "different GcContext")]
fn fetching_a_root_in_the_wrong_context_panics() {
    let a = GcContext::with_config(test_config());
    let b = GcContext::with_config(test_config());
    let ra = a.mutate(|mc| mc.root_persistent::<LeafFamily>(mc.alloc(Leaf(1))));
    b.mutate(|mc| {
        let _ = ra.fetch(&mc);
    });
}

#[test]
fn unrooted_allocation_is_reclaimed() {
    let drops = Rc::new(Cell::new(0));
    let mut ctx = GcContext::with_config(test_config());
    ctx.mutate(|mc| {
        let _ = mc.alloc(Noisy(Rc::clone(&drops)));
    });
    assert_eq!(drops.get(), 0, "nothing dropped before a collection");
    ctx.collect_compacting();
    assert_eq!(drops.get(), 1, "unrooted value must be reclaimed");
    assert_eq!(ctx.live_count(), 0);
}

/// Poisoning keeps dead objects allocated, but they are not live.
#[test]
fn poisoned_dead_objects_are_not_counted_live() {
    let mut ctx = GcContext::with_config(GcConfig {
        poison: Poison::Freed,
        ..test_config()
    });
    let root = ctx.mutate(|mc| {
        let _ = mc.alloc(Leaf(1));
        mc.root_persistent::<LeafFamily>(mc.alloc(Leaf(2)))
    });
    ctx.collect();
    assert_eq!(ctx.live_count(), 1, "plain");
    ctx.mutate(|mc| {
        let _ = mc.alloc(Leaf(3));
    });
    ctx.collect_compacting();
    assert_eq!(ctx.live_count(), 1, "compacting");
    ctx.mutate(|mc| assert_eq!(mc.live_count(), 1));
    drop(root);
}

#[test]
fn rooted_allocation_survives_repeated_collection() {
    let drops = Rc::new(Cell::new(0));
    let mut ctx = GcContext::with_config(test_config());
    let root =
        ctx.mutate(|mc| mc.root_persistent::<NoisyFamily>(mc.alloc(Noisy(Rc::clone(&drops)))));
    ctx.collect_compacting();
    ctx.collect_compacting();
    assert_eq!(drops.get(), 0, "rooted value must survive");
    drop(root);
    ctx.collect_compacting();
    assert_eq!(drops.get(), 1, "dropping the root makes it collectable");
}

/// An object *graph* held across windows and collections.
#[test]
fn object_graph_is_rooted_across_windows() {
    let mut ctx = GcContext::with_config(test_config());
    let root = ctx.mutate(|mc| {
        let tail = mc.alloc(Node {
            tag: 2,
            next: Default::default(),
        });
        let head = mc.alloc(Node {
            tag: 1,
            next: GcRefCell::new(Some(tail)),
        });
        mc.root_persistent::<NodeFamily>(head)
    });

    ctx.collect_compacting();
    ctx.collect_compacting();

    ctx.mutate(|mc| {
        let head = root.fetch(&mc);
        assert_eq!(head.tag, 1);
        let tail = head.next.borrow().expect("edge survived collection");
        assert_eq!(tail.tag, 2);
    });
    assert_eq!(ctx.live_count(), 2, "both nodes retained via one root");
}

#[test]
fn cycles_are_reclaimed() {
    let mut ctx = GcContext::with_config(test_config());
    ctx.mutate(|mc| {
        let a = mc.alloc(Node {
            tag: 1,
            next: Default::default(),
        });
        let b = mc.alloc(Node {
            tag: 2,
            next: GcRefCell::new(Some(a)),
        });
        *field!(a.write(), Node, next).borrow_mut() = Some(b);
    });
    assert_eq!(ctx.live_count(), 2);
    ctx.collect_compacting();
    assert_eq!(ctx.live_count(), 0, "unrooted cycle must not leak");
}

#[test]
fn a_cloned_root_keeps_its_object_until_the_last_clone_drops() {
    let drops = Rc::new(Cell::new(0));
    let mut ctx = GcContext::with_config(test_config());
    let first =
        ctx.mutate(|mc| mc.root_persistent::<NoisyFamily>(mc.alloc(Noisy(Rc::clone(&drops)))));
    let second = first.clone();

    drop(first);
    ctx.collect_compacting();
    assert_eq!(drops.get(), 0, "alive while one root remains");

    drop(second);
    ctx.collect_compacting();
    assert_eq!(drops.get(), 1, "dead once the last root goes");
}

#[test]
fn values_are_dropped_when_the_context_is_dropped() {
    let drops = Rc::new(Cell::new(0));
    {
        let ctx = GcContext::with_config(test_config());
        ctx.mutate(|mc| {
            for _ in 0..5 {
                let _ = mc.alloc(Noisy(Rc::clone(&drops)));
            }
        });
        assert_eq!(drops.get(), 0);
    }
    assert_eq!(drops.get(), 5, "context teardown must run destructors");
}

#[repr(align(16))]
struct Align16(#[allow(dead_code)] [u64; 12]);
#[repr(align(32))]
struct Align32(#[allow(dead_code)] [u64; 4]);
#[repr(align(64))]
struct Align64(#[allow(dead_code)] [u64; 8]);

macro_rules! impl_plain {
    ($($t:ty),*) => {$(
        // SAFETY: contains no `Gc`.
        unsafe impl Trace for $t { fn trace(&self, _: &mut Tracer<'_>) {} }
        impl Finalize for $t {}
    )*};
}
impl_plain!(Align16, Align32, Align64);

/// Every slot satisfies the stored type's alignment.
#[test]
fn slots_respect_type_alignment() {
    let ctx = GcContext::with_config(test_config());
    ctx.mutate(|mc| {
        for i in 0..200u64 {
            let a = mc.alloc(Align16([i; 12]));
            let b = mc.alloc(Align32([i; 4]));
            let c = mc.alloc(Align64([i; 8]));
            assert_eq!((&*a as *const Align16 as usize) % 16, 0);
            assert_eq!((&*b as *const Align32 as usize) % 32, 0);
            assert_eq!((&*c as *const Align64 as usize) % 64, 0);
        }
    });
}

#[test]
fn an_all_garbage_heap_releases_its_pools() {
    /// Enough leaves to span two of sticky's 32 KiB blocks and many 4 KiB
    /// windowed pools, so releasing just one pool is not enough.
    const LEAVES: u32 = 1_500;
    // Poisoned dead slots stay allocated, so no pool would be released.
    let mut ctx = GcContext::with_config(GcConfig {
        poison: Poison::Off,
        page_size: SMALL_PAGE,
        ..test_config()
    });
    ctx.mutate(|mc| {
        for i in 0..LEAVES {
            let _ = mc.alloc(Leaf(i));
        }
    });
    let before = ctx.pool_count();
    assert!(
        before > 1,
        "precondition: the leaves fill several pools, not {before}"
    );
    ctx.collect_compacting();
    assert_eq!(ctx.pool_count(), 0, "all-garbage heap must return memory");
}

/// `#[derive(Trace)]` must visit every field, so a derived container keeps
/// its referents alive.
#[test]
fn derived_trace_visits_fields() {
    #[derive(DTrace, DFinalize)]
    struct Derived<'gc> {
        a: Gc<'gc, Leaf>,
        b: Option<Gc<'gc, Leaf>>,
        #[unsafe_ignore_trace]
        tag: u32,
    }

    enum DerivedFamily {}
    impl Rootable for DerivedFamily {
        type Branded<'gc> = Derived<'gc>;
    }

    let mut ctx = GcContext::with_config(test_config());
    let root = ctx.mutate(|mc| {
        let d = mc.alloc(Derived {
            a: mc.alloc(Leaf(1)),
            b: Some(mc.alloc(Leaf(2))),
            tag: 7,
        });
        mc.root_persistent::<DerivedFamily>(d)
    });

    ctx.collect_compacting();

    ctx.mutate(|mc| {
        let d = root.fetch(&mc);
        assert_eq!(d.a.0, 1, "derived trace kept field `a` alive");
        assert_eq!(d.b.unwrap().0, 2, "and the Option field");
        assert_eq!(d.tag, 7);
    });
    assert_eq!(ctx.live_count(), 3, "container + both leaves");
}

/// An ignored field is not traced, so its referent is collectable.
#[test]
fn unsafe_ignore_trace_skips_the_field() {
    #[derive(DTrace, DFinalize)]
    struct Ignores<'gc> {
        kept: Gc<'gc, Leaf>,
        #[unsafe_ignore_trace]
        #[allow(dead_code)]
        hidden: Gc<'gc, Leaf>,
    }

    enum IgnoresFamily {}
    impl Rootable for IgnoresFamily {
        type Branded<'gc> = Ignores<'gc>;
    }

    let mut ctx = GcContext::with_config(test_config());
    let (root, weak_hidden) = ctx.mutate(|mc| {
        let hidden = mc.alloc(Leaf(99));
        let v = mc.alloc(Ignores {
            kept: mc.alloc(Leaf(1)),
            hidden,
        });
        (
            mc.root_persistent::<IgnoresFamily>(v),
            mc.downgrade_persistent::<LeafFamily>(hidden),
        )
    });

    ctx.collect_compacting();

    ctx.mutate(|mc| {
        assert_eq!(root.fetch(&mc).kept.0, 1, "traced field survived");
        assert!(
            weak_hidden.upgrade(&mc).is_none(),
            "ignored field must not be traced, so it is collectable"
        );
    });
}

#[test]
fn gc_ref_cell_borrows_and_traces() {
    struct Holder<'gc> {
        slot: GcRefCell<Option<Gc<'gc, Leaf>>>,
    }
    // SAFETY: forwards to the cell.
    unsafe impl<'gc> Trace for Holder<'gc> {
        fn trace(&self, t: &mut Tracer<'_>) {
            self.slot.trace(t);
        }
    }
    impl Finalize for Holder<'_> {}
    enum HolderFamily {}
    impl Rootable for HolderFamily {
        type Branded<'gc> = Holder<'gc>;
    }

    let mut ctx = GcContext::with_config(test_config());
    let root = ctx.mutate(|mc| {
        let h = mc.alloc(Holder {
            slot: GcRefCell::new(None),
        });
        *field!(h.write(), Holder, slot).borrow_mut() = Some(mc.alloc(Leaf(5)));
        mc.root_persistent::<HolderFamily>(h)
    });

    ctx.collect_compacting();

    ctx.mutate(|mc| {
        let h = root.fetch(&mc);
        assert_eq!(h.slot.borrow().unwrap().0, 5, "cell contents traced");
        assert!(h.slot.try_borrow().is_ok());
        let _guard = field!(h.write(), Holder, slot).borrow_mut();
        assert!(
            h.slot.try_borrow().is_err(),
            "try_borrow reports the conflict instead of panicking"
        );
    });
}

#[test]
fn new_cyclic_builds_a_self_reference() {
    struct SelfRef<'gc> {
        me: Weak<'gc, SelfRef<'gc>>,
        tag: u32,
    }
    // SAFETY: the only field is weak, which is not an edge.
    unsafe impl<'gc> Trace for SelfRef<'gc> {
        fn trace(&self, _: &mut Tracer<'_>) {}
    }
    impl Finalize for SelfRef<'_> {}

    let ctx = GcContext::with_config(test_config());
    ctx.mutate(|mc| {
        let gc = mc.new_cyclic(|weak| {
            // Not yet initialised, so it must not upgrade.
            assert!(
                weak.upgrade(&mc).is_none(),
                "weak must not upgrade during construction"
            );
            SelfRef { me: weak, tag: 42 }
        });

        assert_eq!(gc.tag, 42);
        let back = gc.me.upgrade(&mc).expect("upgrades once initialised");
        assert_eq!(back.tag, 42);
        assert!(Gc::ptr_eq(&gc, &back), "weak resolves to the same object");
    });
}

#[test]
fn new_cyclic_result_is_a_normal_object() {
    struct Node2<'gc> {
        me: Weak<'gc, Node2<'gc>>,
    }
    // SAFETY: weak only.
    unsafe impl<'gc> Trace for Node2<'gc> {
        fn trace(&self, _: &mut Tracer<'_>) {}
    }
    impl Finalize for Node2<'_> {}
    enum Node2Family {}
    impl Rootable for Node2Family {
        type Branded<'gc> = Node2<'gc>;
    }

    let mut ctx = GcContext::with_config(test_config());
    // Unrooted: must be collected like anything else.
    ctx.mutate(|mc| {
        let _ = mc.new_cyclic(|me| Node2 { me });
    });
    assert_eq!(ctx.live_count(), 1);
    ctx.collect_compacting();
    assert_eq!(
        ctx.live_count(),
        0,
        "cyclic allocation is still collectable"
    );

    // Rooted: survives, and the self-weak still resolves.
    let root = ctx.mutate(|mc| mc.root_persistent::<Node2Family>(mc.new_cyclic(|me| Node2 { me })));
    ctx.collect_compacting();
    ctx.mutate(|mc| {
        assert!(root.fetch(&mc).me.upgrade(&mc).is_some());
    });
}

/// An initialiser that panics leaves no weak-table slot behind.
#[test]
fn new_cyclic_that_panics_releases_its_weak_slot() {
    let mut ctx = GcContext::with_config(test_config());
    let before = ctx.weak_entry_count();
    let built = std::panic::catch_unwind(core::panic::AssertUnwindSafe(|| {
        ctx.mutate(|mc| {
            let _ = mc.new_cyclic::<Leaf, _>(|_| panic!("initialiser failed"));
        });
    }));
    assert!(built.is_err(), "precondition: the initialiser panicked");
    ctx.collect_compacting();
    assert_eq!(ctx.weak_entry_count(), before, "the reserved slot leaked");
}

#[test]
fn raw_round_trip_preserves_identity() {
    let ctx = GcContext::with_config(test_config());
    ctx.mutate(|mc| {
        let gc = mc.alloc(Leaf(7));
        let raw = gc.into_raw();
        // SAFETY: `raw` came from `into_raw` and the object is live for the
        // whole window.
        let back = unsafe { Gc::<Leaf>::from_erased_raw(raw.cast::<u8>()) };
        assert_eq!(back.0, 7);
        assert!(Gc::ptr_eq(&gc, &back));
    });
}

/// A request from inside a window is recorded, not acted on, and serviced at
/// the next safepoint. This is what a free-standing `force_collect()` maps
/// onto: collection cannot happen in-window, so the call becomes a request.
#[test]
fn request_from_a_window_is_serviced_at_the_safepoint() {
    let drops = Rc::new(Cell::new(0));
    let mut ctx = GcContext::with_config(test_config());

    ctx.mutate(|mc| {
        let _ = mc.alloc(Noisy(Rc::clone(&drops)));
        mc.request_collect();
        assert!(mc.collect_requested());
        // Nothing collected yet: the window is still open.
        assert_eq!(drops.get(), 0);
    });

    assert!(ctx.collect_requested(), "request survives the window");
    assert!(ctx.safepoint(), "safepoint services the request");
    assert_eq!(drops.get(), 1, "collection happened at the safepoint");
    assert!(!ctx.collect_requested(), "request cleared");
}

#[test]
fn safepoint_is_a_no_op_without_a_request() {
    let mut ctx = GcContext::with_config(test_config());
    ctx.mutate(|mc| {
        let _ = mc.alloc(Leaf(1));
    });
    assert!(!ctx.safepoint(), "no request, no collection");
    assert_eq!(ctx.collections(), 0);
    assert_eq!(ctx.live_count(), 1, "garbage still present until collected");
}

#[test]
fn explicit_collect_clears_a_pending_request() {
    let mut ctx = GcContext::with_config(test_config());
    ctx.mutate(|mc| mc.request_collect());
    assert!(ctx.collect_requested());
    ctx.collect_compacting();
    assert!(
        !ctx.collect_requested(),
        "an explicit collect satisfies the pending request"
    );
    assert!(!ctx.safepoint(), "and the safepoint then does nothing");
}

/// Heap growth past the threshold requests a collection on its own, so a
/// long-running loop reclaims memory without the embedder tracking pressure.
#[test]
fn heap_growth_requests_a_collection() {
    let leaf = leaf_bytes();
    let mut ctx = GcContext::with_config(test_config());
    ctx.set_collect_trigger(every_bytes(32 * leaf));

    ctx.mutate(|mc| {
        assert!(!mc.collect_requested(), "quiet to begin with");
        for i in 0..31u32 {
            let _ = mc.alloc(Leaf(i));
        }
        assert!(!mc.collect_requested(), "still below the threshold");
        let _ = mc.alloc(Leaf(99));
        assert!(
            mc.collect_requested(),
            "crossing the allocation threshold must request a collection"
        );
    });

    assert!(ctx.safepoint(), "and the safepoint services it");
    assert_eq!(ctx.live_count(), 0, "all of it was garbage");
}

/// A rooted graph survives a threshold-driven collection, i.e. the automatic
/// request does not change collection semantics.
#[test]
fn automatic_collection_respects_roots() {
    let mut ctx = GcContext::with_config(test_config());
    ctx.set_collect_trigger(every_bytes(8 * leaf_bytes()));

    let root = ctx.mutate(|mc| {
        let kept = mc.root_persistent::<LeafFamily>(mc.alloc(Leaf(7)));
        for i in 0..64u64 {
            let _ = mc.alloc(Align64([i; 8]));
        }
        kept
    });

    assert!(ctx.safepoint());
    ctx.mutate(|mc| assert_eq!(root.fetch(&mc).0, 7, "root survived"));
    assert_eq!(ctx.live_count(), 1, "only the rooted object remains");
}

/// Collection from inside a long-lived window, with the caller tracing its
/// own roots. This is the escape hatch for embedders whose context holds a
/// window for its whole lifetime (boa's `Context`), where `collect` can never
/// be called because the `&'gc` borrow is outstanding.
#[test]
fn collect_at_safepoint_honours_traced_roots() {
    let drops = Rc::new(Cell::new(0));
    let ctx = GcContext::with_config(test_config());

    ctx.mutate(|mc| {
        let kept = mc.alloc(Noisy(Rc::clone(&drops)));
        let _garbage = mc.alloc(Noisy(Rc::clone(&drops)));
        assert_eq!(mc.live_count(), 2);

        // SAFETY: `kept` is the only live handle and it is traced below;
        // `_garbage` is deliberately not, so it must be reclaimed.
        unsafe {
            ctx.collect_at_safepoint(|tracer| tracer.visit(&kept));
        }

        assert_eq!(drops.get(), 1, "untraced garbage reclaimed");
        assert_eq!(mc.live_count(), 1, "traced root survived");
    });
}

/// Objects reachable *through* a traced root survive too — the external
/// roots feed the same mark worklist as the root table.
#[test]
fn collect_at_safepoint_marks_transitively() {
    let ctx = GcContext::with_config(test_config());
    ctx.mutate(|mc| {
        let tail = mc.alloc(Node {
            tag: 2,
            next: Default::default(),
        });
        let head = mc.alloc(Node {
            tag: 1,
            next: GcRefCell::new(Some(tail)),
        });
        let _garbage = mc.alloc(Node {
            tag: 99,
            next: Default::default(),
        });
        assert_eq!(mc.live_count(), 3);

        // SAFETY: only `head` (and what it reaches) is live and traced.
        unsafe {
            ctx.collect_at_safepoint(|tracer| tracer.visit(&head));
        }

        assert_eq!(mc.live_count(), 2, "head + tail retained, garbage swept");
        assert_eq!(head.next.borrow().expect("edge survived").tag, 2);
    });
}

/// The root table still applies during a safepoint collection.
#[test]
fn collect_at_safepoint_still_honours_persistent_roots() {
    let ctx = GcContext::with_config(test_config());
    let root = ctx.mutate(|mc| mc.root_persistent::<LeafFamily>(mc.alloc(Leaf(7))));
    ctx.mutate(|mc| {
        let _garbage = mc.alloc(Leaf(99));
        // SAFETY: no untraced handles are live across the call.
        unsafe {
            ctx.collect_at_safepoint(|_| {});
        }
        assert_eq!(mc.live_count(), 1, "persistent root retained");
        assert_eq!(root.fetch(&mc).0, 7);
    });
}

/// The heap verifier reports an edge marking never saw: `Flaky` hides its
/// child the first time it is traced (marking) and reports it afterwards
/// (verification), as a `Trace` impl that misses a field on some path does.
#[test]
#[should_panic(expected = "[heap-verify]")]
fn heap_verifier_reports_an_edge_marking_missed() {
    struct Flaky<'gc> {
        child: Gc<'gc, Leaf>,
        traced: Cell<bool>,
    }
    // SAFETY: deliberately not: the first trace hides the edge.
    unsafe impl Trace for Flaky<'_> {
        fn trace(&self, v: &mut Tracer<'_>) {
            if self.traced.replace(true) {
                v.visit(&self.child);
            }
        }
    }
    impl Finalize for Flaky<'_> {}
    enum FlakyFamily {}
    impl Rootable for FlakyFamily {
        type Branded<'gc> = Flaky<'gc>;
    }

    let mut ctx = GcContext::with_config(GcConfig {
        verify_heap: true,
        ..test_config()
    });
    let _root = ctx.mutate(|mc| {
        let child = mc.alloc(Leaf(1));
        mc.root_persistent::<FlakyFamily>(mc.alloc(Flaky {
            child,
            traced: Cell::new(false),
        }))
    });
    ctx.collect_compacting();
}

/// The heap verifier reports an edge to another context's object, which
/// marking would otherwise mark in that context's heap.
#[test]
#[should_panic(expected = "not an object of this heap")]
fn heap_verifier_reports_an_edge_into_another_heap() {
    // SAFETY: test-only: deliberately stores `b`'s object in `a`'s; nothing
    // outlives either context.
    let a = unsafe {
        DetachedContext::with_config(GcConfig {
            verify_heap: true,
            ..test_config()
        })
    };
    // SAFETY: as above.
    let b = unsafe { DetachedContext::with_config(test_config()) };
    let foreign = b.mc().alloc(Leaf(1));
    let _holder = a.mc().root(a.mc().alloc(GcRefCell::new(Some(foreign))));
    // SAFETY: every live handle of `a` is rooted.
    unsafe { a.collect_at_safepoint(|_| {}) };
}
