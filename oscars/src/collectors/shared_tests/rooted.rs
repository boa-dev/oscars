// Shared collector tests of `RootHandle`, `RootPin` and `TracedRef`,
// the rooted public handles. See `fixtures.rs`.

use super::*;

#[test]
fn root_handle_keeps_its_object_alive() {
    let drops = Rc::new(Cell::new(0));
    let mut ctx = GcContext::with_config(test_config());
    let root = ctx.mutate(|mc| mc.root_erased(mc.alloc(Noisy(Rc::clone(&drops)))));
    let clone = root.clone();
    ctx.collect();
    ctx.collect_compacting();
    ctx.collect_compacting();
    assert_eq!(drops.get(), 0, "rooted value must survive");
    drop(root);
    ctx.collect_compacting();
    assert_eq!(drops.get(), 0, "the clone still roots it");
    drop(clone);
    ctx.collect_compacting();
    assert_eq!(
        drops.get(),
        1,
        "the last handle dropped makes it collectable"
    );
}

#[test]
fn root_in_same_context_roots_the_other_object() {
    let drops = Rc::new(Cell::new(0));
    let mut ctx = GcContext::with_config(test_config());
    let (first, second) = ctx.mutate(|mc| {
        let first = mc.root_erased(mc.alloc(Leaf(1)));
        let gc = mc.alloc(Noisy(Rc::clone(&drops)));
        // SAFETY: `gc` is a live object of `first`'s context.
        let second = unsafe { first.root_in_same_context(gc) };
        (first, second)
    });
    assert_eq!(second.heap_id(), first.heap_id());
    ctx.collect_compacting();
    assert_eq!(drops.get(), 0, "the new root keeps its object alive");
    drop(second);
    ctx.collect_compacting();
    assert_eq!(drops.get(), 1);
    drop(first);
}

/// Two windows of mutate-scoped contexts cannot even be mixed (the brands
/// differ); two detached windows are both `'static`, so `get_in` checks.
#[test]
#[should_panic(expected = "root used in a different GcContext")]
fn typed_root_checks_its_context() {
    // SAFETY: no handle outlives its context.
    let a = unsafe { DetachedContext::with_config(test_config()) };
    // SAFETY: as above.
    let b = unsafe { DetachedContext::with_config(test_config()) };
    let root = a.mc().root(a.mc().alloc(Leaf(1)));
    let _ = root.get_in(b.mc());
}

/// Two detached contexts on one thread, for the cross-context checks.
fn two_detached_contexts() -> (DetachedContext, DetachedContext) {
    // SAFETY: no handle outlives its context; the one mixed use panics.
    unsafe {
        (
            DetachedContext::with_config(test_config()),
            DetachedContext::with_config(test_config()),
        )
    }
}

/// Downgrading another context's object would record this context's weak
/// entry in that object's header, where its own context reads it back.
#[test]
#[should_panic(expected = "not live in this GcContext")]
fn downgrade_rejects_another_contexts_object() {
    let (a, b) = two_detached_contexts();
    let leaf = a.mc().alloc(Leaf(1));
    let _ = b.mc().downgrade(leaf);
}

#[test]
#[should_panic(expected = "not live in this GcContext")]
fn root_rejects_another_contexts_object() {
    let (a, b) = two_detached_contexts();
    let leaf = a.mc().alloc(Leaf(1));
    let _ = b.mc().root(leaf);
}

#[test]
#[should_panic(expected = "not live in this GcContext")]
fn traced_ref_rejects_another_contexts_object() {
    let (a, b) = two_detached_contexts();
    let leaf = a.mc().alloc(Leaf(1));
    let _ = b.mc().traced_ref(leaf);
}

/// Dropping handles after their context is safe (Miri-clean): only the
/// table, which the handles share, is touched.
#[test]
fn roots_may_be_dropped_after_their_context() {
    let drops = Rc::new(Cell::new(0));
    let ctx = GcContext::with_config(test_config());
    let (erased, typed) = ctx.mutate(|mc| {
        let gc = mc.alloc(Noisy(Rc::clone(&drops)));
        (mc.root_erased(gc), mc.root_persistent::<NoisyFamily>(gc))
    });
    let clone = erased.clone();
    drop(ctx);
    assert_eq!(drops.get(), 1, "the context destroys rooted objects too");
    let late = clone.clone();
    drop(erased);
    drop(typed);
    drop(clone);
    drop(late);
}

#[test]
#[should_panic(expected = "after its GcContext was dropped")]
fn reading_a_root_after_its_context_panics() {
    let ctx = GcContext::with_config(test_config());
    let root = ctx.mutate(|mc| mc.root_erased(mc.alloc(Leaf(1))));
    drop(ctx);
    let _ = root.get();
}

/// A detached heap dropped while a [`RootPin`] is alive keeps the pinned
/// object: the embedder still holds a borrow into it. The heap is leaked.
#[test]
#[cfg_attr(
    miri,
    ignore = "leaks the heap by design; the miri-leaks CI step runs it with -Zmiri-ignore-leaks"
)]
fn dropping_a_detached_heap_under_a_pin_keeps_the_pinned_object() {
    let drops = Rc::new(Cell::new(0));
    // SAFETY: the one handle used after the drop is a borrow the pin keeps.
    let ctx = unsafe {
        DetachedContext::with_config(GcConfig {
            poison: Poison::Freed,
            ..test_config()
        })
    };
    let mc = *ctx.mc();
    let root = mc.root(mc.alloc(Held(Rc::clone(&drops), 7)));
    let pin = root.as_handle().pin();
    let held = root.get_detached();
    let borrowed: &Held = &held;
    drop(ctx);
    assert_eq!(borrowed.1, 7, "the pinned object was freed");
    assert_eq!(drops.get(), 0, "the pinned object was destroyed");
    drop(pin);
    drop(root);
}

/// Without a pin, dropping a detached heap destroys its objects, rooted
/// ones too.
#[test]
fn dropping_a_detached_heap_destroys_its_objects() {
    let drops = Rc::new(Cell::new(0));
    // SAFETY: no handle of the window is used after the drop.
    let ctx = unsafe { DetachedContext::with_config(test_config()) };
    let root = ctx.mc().root(ctx.mc().alloc(Held(Rc::clone(&drops), 7)));
    drop(ctx);
    assert_eq!(drops.get(), 1);
    drop(root);
}

/// Counts its drops and carries a value to read back.
struct Held(Rc<Cell<u32>>, u64);
// SAFETY: contains no `Gc`.
unsafe impl Trace for Held {
    fn trace(&self, _: &mut Tracer<'_>) {}
}
impl Finalize for Held {}
impl Drop for Held {
    fn drop(&mut self) {
        self.0.set(self.0.get() + 1);
    }
}

#[test]
#[should_panic(expected = "different GcContext")]
fn root_handle_in_another_context_panics() {
    let a = GcContext::with_config(test_config());
    let b = GcContext::with_config(test_config());
    let root = a.mutate(|mc| mc.root_erased(mc.alloc(Leaf(1))));
    b.mutate(|mc| {
        let _ = root.get_in(&mc);
    });
}

#[test]
#[should_panic(expected = "different GcContext")]
fn traced_ref_in_another_context_panics() {
    let a = GcContext::with_config(test_config());
    let b = GcContext::with_config(test_config());
    let (_keep, traced) = a.mutate(|mc| {
        let leaf = mc.alloc(Leaf(1));
        (mc.root_erased(leaf), mc.traced_ref(leaf))
    });
    b.mutate(|mc| {
        let _ = traced.get_in(&mc);
    });
}

/// Strong while its owner is reachable; not a root, so it dies with
/// the owner; `root` keeps the target past the owner.
#[test]
fn traced_ref_marks_its_target_strongly() {
    let drops = Rc::new(Cell::new(0));
    let mut ctx = GcContext::with_config(test_config());
    let (owner_root, traced) = ctx.mutate(|mc| {
        let target = mc.alloc(Noisy(Rc::clone(&drops)));
        let traced = mc.traced_ref(target);
        let owner = mc.alloc(owner(Vec::from([traced])));
        (mc.root_persistent::<OwnerFamily<Noisy>>(owner), traced)
    });
    ctx.collect();
    ctx.collect_compacting();
    assert_eq!(drops.get(), 0, "a traced owner keeps its target");
    let rooted = ctx
        .mutate(|mc| traced.root(&mc).map(Root::erase))
        .expect("target alive");
    drop(owner_root);
    ctx.collect_compacting();
    assert_eq!(drops.get(), 0, "the root from `TracedRef::root` keeps it");
    drop(rooted);
    ctx.collect_compacting();
    assert_eq!(drops.get(), 1, "not a root: dies with its owner");
    ctx.mutate(|mc| {
        assert!(traced.get_in(&mc).is_none());
        assert!(traced.root(&mc).is_none());
    });
}

/// Two owners referring to each other through traced references, and
/// nothing else: a cycle, collected like any other, whether or not it
/// survived an earlier collection.
#[test]
fn traced_ref_cycles_are_collected() {
    struct Link(Owner<Link>);
    // SAFETY: forwards to the owner.
    unsafe impl Trace for Link {
        fn trace(&self, tracer: &mut Tracer<'_>) {
            self.0.trace(tracer);
        }
    }
    impl Finalize for Link {}
    enum LinkFamily {}
    impl Rootable for LinkFamily {
        type Branded<'gc> = Link;
    }

    let mut ctx = GcContext::with_config(test_config());
    let cycle = |ctx: &GcContext| {
        ctx.mutate(|mc| {
            let a = mc.alloc(Link(owner(Vec::new())));
            let b = mc.alloc(Link(owner(Vec::from([mc.traced_ref(a)]))));
            field!(field!(a.write(), Link, 0), Owner, refs)
                .borrow_mut()
                .push(mc.traced_ref(b));
            (
                mc.root_persistent::<LinkFamily>(a),
                mc.downgrade_persistent::<LinkFamily>(a),
                mc.downgrade_persistent::<LinkFamily>(b),
            )
        })
    };
    let (root, young_a, young_b) = cycle(&ctx);
    drop(root);
    ctx.collect();
    ctx.mutate(|mc| {
        for weak in [young_a, young_b] {
            assert!(!weak.is_alive(&mc), "the young cycle leaked");
        }
    });

    // Rooted through one collection, then left unreachable.
    let (root, old_a, old_b) = cycle(&ctx);
    ctx.collect();
    drop(root);
    ctx.collect();
    ctx.mutate(|mc| {
        for weak in [old_a, old_b] {
            assert!(!weak.is_alive(&mc), "the old cycle leaked");
        }
    });
}

/// A reference whose target died in a collection does not
/// resolve, even once another object takes its weak-table slot.
#[test]
fn stale_traced_ref_fails_its_generation_check() {
    let mut ctx = GcContext::with_config(test_config());
    let stale = ctx.mutate(|mc| mc.traced_ref(mc.alloc(Leaf(1))));
    ctx.collect();
    ctx.mutate(|mc| assert!(stale.get_in(&mc).is_none(), "dead target resolved"));
    let (fresh, _keep) = ctx.mutate(|mc| {
        let leaf = mc.alloc(Leaf(2));
        (mc.traced_ref(leaf), mc.root_erased(leaf))
    });
    assert_eq!(
        stale.key().key.index(),
        fresh.key().key.index(),
        "precondition: the slot is reused"
    );
    ctx.mutate(|mc| {
        assert!(stale.get_in(&mc).is_none(), "stale reference resolved");
        assert_eq!(fresh.get_in(&mc).expect("fresh target alive").0, 2);
    });
}

/// Another context's reference, stored in this heap, marks nothing
/// here: its index means nothing in this weak table.
#[test]
fn foreign_traced_refs_are_not_traced() {
    let a = GcContext::with_config(test_config());
    let mut b = GcContext::with_config(test_config());
    let (_keep, foreign) = a.mutate(|mc| {
        let leaf = mc.alloc(Leaf(1));
        (mc.root_erased(leaf), mc.traced_ref(leaf))
    });
    let (_owner, bystander) = b.mutate(|mc| {
        let bystander = mc.alloc(Leaf(2));
        let weak = mc.downgrade_persistent::<LeafFamily>(bystander);
        let owner = mc.alloc(owner(Vec::from([foreign])));
        (mc.root_persistent::<OwnerFamily<Leaf>>(owner), weak)
    });
    b.collect_compacting();
    b.mutate(|mc| {
        assert!(
            !bystander.is_alive(&mc),
            "a foreign reference retained an object"
        )
    });
}
