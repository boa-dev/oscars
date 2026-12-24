// Shared collector tests of the finalization contract. See
// `fixtures.rs`.

use super::*;

/// A caught panic's message, whether it was raised with a literal or a
/// formatted string.
#[cfg(feature = "std")]
fn panic_message(payload: &(dyn core::any::Any + Send)) -> &str {
    payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or_default()
}

enum FieldOwnerFamily {}
impl Rootable for FieldOwnerFamily {
    type Branded<'gc> = FieldOwner;
}

/// A dead object's fields are finalized, through every container that owns
/// them by value, in a compacting and in a plain collection, whether or not
/// the object survived an earlier collection, and at teardown.
#[test]
fn field_finalizers_run_on_every_collection_and_teardown() {
    take_field_finalizers();
    let mut ctx = GcContext::with_config(test_config());
    alloc_owners(&ctx, 3);
    ctx.collect_compacting();
    assert_eq!(
        take_field_finalizers(),
        3 * FIELDS_PER_OWNER,
        "compacting collection"
    );

    // Survives a collection rooted, then dies.
    let root = ctx.mutate(|mc| mc.root_persistent::<FieldOwnerFamily>(mc.alloc(new_owner())));
    ctx.collect();
    drop(root);
    ctx.collect();
    assert_eq!(take_field_finalizers(), FIELDS_PER_OWNER, "plain collection");

    alloc_owners(&ctx, 2);
    drop(ctx);
    assert_eq!(take_field_finalizers(), 2 * FIELDS_PER_OWNER, "teardown");
}

/// Every finalizer, a field's included, runs before any object is dropped:
/// a field finalizer that reads another dead object's Rust-owned storage
/// (Boa's map-iterator lock unlocking its map) finds it intact, on a cycle
/// and with the map allocated first, in a compacting collection, a plain
/// collection and at teardown. The lock's `Drop` runs after the map is gone
/// and does nothing.
#[test]
fn field_finalizer_sees_another_dead_objects_storage_intact() {
    take_unlocks();
    let mut ctx = GcContext::with_config(test_config());
    build_locked_map_cycle(&ctx);
    ctx.collect_compacting();
    assert_eq!(
        take_unlocks(),
        ["unlocked an intact map"],
        "compacting collection"
    );
    build_locked_map_cycle(&ctx);
    ctx.collect();
    assert_eq!(
        take_unlocks(),
        ["unlocked an intact map"],
        "plain collection"
    );
    assert_eq!(ctx.live_count(), 0);
    build_locked_map_cycle(&ctx);
    drop(ctx);
    assert_eq!(take_unlocks(), ["unlocked an intact map"], "teardown");
}

/// An ephemeron owns its value inline, so a dead ephemeron finalizes its
/// value, whether or not the key is still alive.
#[test]
fn ephemeron_value_is_finalized_with_the_ephemeron() {
    take_field_finalizers();
    let mut ctx = GcContext::with_config(test_config());
    let key = ctx.mutate(|mc| {
        let key = mc.alloc(Leaf(1));
        let _ = mc.alloc_ephemeron(key, Tracked);
        let _ = mc.alloc_ephemeron(mc.alloc(Leaf(2)), Tracked);
        mc.root_persistent::<LeafFamily>(key)
    });
    ctx.collect();
    assert_eq!(take_field_finalizers(), 2);
    drop(key);
}

/// In debug builds, a `Drop` that dereferences another dead object panics,
/// whichever of the two is dropped first: the whole batch is marked freed
/// before the first drop.
#[test]
#[cfg(all(feature = "std", debug_assertions))]
fn drop_dereferencing_another_dead_object_panics() {
    /// Reads the object it points at from its `Drop`, which the contract
    /// forbids.
    struct Reader<'gc> {
        other: GcRefCell<Option<Gc<'gc, Leaf>>>,
    }
    // SAFETY: forwards to the cell.
    unsafe impl Trace for Reader<'_> {
        fn trace(&self, tracer: &mut Tracer<'_>) {
            self.other.trace(tracer);
        }
    }
    impl Finalize for Reader<'_> {}
    impl Drop for Reader<'_> {
        fn drop(&mut self) {
            if let Some(leaf) = *self.other.borrow() {
                core::hint::black_box(leaf.0);
            }
        }
    }

    for reader_first in [true, false] {
        let mut ctx = GcContext::with_config(test_config());
        ctx.mutate(|mc| {
            let (reader, leaf);
            if reader_first {
                reader = mc.alloc(Reader {
                    other: GcRefCell::new(None),
                });
                leaf = mc.alloc(Leaf(1));
            } else {
                leaf = mc.alloc(Leaf(1));
                reader = mc.alloc(Reader {
                    other: GcRefCell::new(None),
                });
            }
            *field!(reader.write(), Reader, other).borrow_mut() = Some(leaf);
        });
        let panic = std::panic::catch_unwind(core::panic::AssertUnwindSafe(|| {
            ctx.collect();
        }))
        .err()
        .unwrap_or_else(|| {
            panic!(
                "reading a dead object from a `Drop` did not panic; reader first: {reader_first}"
            )
        });
        let message = panic_message(&*panic);
        assert!(
            message.contains("[use-after-free]"),
            "reader first: {reader_first}: {message}"
        );
    }
}

type Keeper<'gc> = GcRefCell<Option<Gc<'gc, Leaf>>>;
enum KeeperFamily {}
impl Rootable for KeeperFamily {
    type Branded<'gc> = Keeper<'gc>;
}

/// Dies with `victim`; its finalizer stores `victim` into the live
/// `keeper`.
struct Reviver<'gc> {
    keeper: Gc<'gc, Keeper<'gc>>,
    victim: Gc<'gc, Leaf>,
}
// SAFETY: visits both edges.
unsafe impl Trace for Reviver<'_> {
    fn trace(&self, tracer: &mut Tracer<'_>) {
        tracer.visit(&self.keeper);
        tracer.visit(&self.victim);
    }
}
impl Finalize for Reviver<'_> {
    fn finalize(&self) {
        *self.keeper.write().borrow_mut() = Some(self.victim);
    }
}

/// A finalizer that stores a dead object into a live one revives it, in a
/// plain and in a compacting collection, whether or not the live object
/// survived an earlier collection.
#[test]
fn a_finalizer_revives_the_object_it_stores_in_a_live_one() {
    for (compacting, old_keeper) in [(false, false), (false, true), (true, false), (true, true)] {
        let mut ctx = GcContext::with_config(test_config());
        let keeper =
            ctx.mutate(|mc| mc.root_persistent::<KeeperFamily>(mc.alloc(GcRefCell::new(None))));
        if old_keeper {
            ctx.collect();
        }
        ctx.mutate(|mc| {
            let victim = mc.alloc(Leaf(1));
            let _ = mc.alloc(Reviver {
                keeper: keeper.fetch(&mc),
                victim,
            });
        });
        if compacting {
            ctx.collect_compacting();
        } else {
            ctx.collect();
        }
        for _ in 0..2 {
            ctx.mutate(|mc| {
                // These reuse the victim's slot if it was freed.
                for i in 0..64 {
                    let _ = mc.alloc(Leaf(0xDEAD_0000 + i));
                }
                let victim = keeper.fetch(&mc).borrow().expect("the finalizer stored it");
                assert_eq!(victim.0, 1, "compacting: {compacting}, old keeper: {old_keeper}");
            });
            ctx.collect();
        }
    }
}

/// A finalizer that panics does not stop the collection: every other dead
/// object is still finalized, once, and freed, and the panic resumes after.
#[test]
#[cfg(feature = "std")]
fn a_panicking_finalizer_is_resumed_once_the_collection_completes() {
    thread_local! {
        static FINALIZED: Cell<u32> = const { Cell::new(0) };
    }
    struct Counted;
    // SAFETY: no edges.
    unsafe impl Trace for Counted {
        fn trace(&self, _: &mut Tracer<'_>) {}
    }
    impl Finalize for Counted {
        fn finalize(&self) {
            FINALIZED.with(|f| f.set(f.get() + 1));
        }
    }
    struct Panics;
    // SAFETY: no edges.
    unsafe impl Trace for Panics {
        fn trace(&self, _: &mut Tracer<'_>) {}
    }
    impl Finalize for Panics {
        fn finalize(&self) {
            panic!("finalizer panics");
        }
    }

    let mut ctx = GcContext::with_config(test_config());
    ctx.mutate(|mc| {
        for i in 0..17 {
            if i == 8 {
                let _ = mc.alloc(Panics);
            } else {
                let _ = mc.alloc(Counted);
            }
        }
    });
    let panic = std::panic::catch_unwind(core::panic::AssertUnwindSafe(|| {
        ctx.collect();
    }))
    .expect_err("the finalizer's panic is resumed");
    assert_eq!(panic.downcast_ref::<&str>(), Some(&"finalizer panics"));
    assert_eq!(FINALIZED.with(Cell::get), 16);
    assert_eq!(ctx.live_count(), 0, "the dead are freed");
    ctx.collect();
    assert_eq!(
        FINALIZED.with(Cell::get),
        16,
        "each dead object is finalized once"
    );
}

/// A `Drop` that panics leaves the rest of its batch dropped and freed.
#[test]
#[cfg(feature = "std")]
fn a_panicking_drop_leaves_the_rest_of_its_batch_dropped() {
    thread_local! {
        static DROPS: Cell<usize> = const { Cell::new(0) };
    }
    struct Counted;
    // SAFETY: no edges.
    unsafe impl Trace for Counted {
        fn trace(&self, _: &mut Tracer<'_>) {}
    }
    impl Finalize for Counted {}
    impl Drop for Counted {
        fn drop(&mut self) {
            let n = DROPS.with(|d| {
                d.set(d.get() + 1);
                d.get()
            });
            // The first of the batch, whatever the order.
            assert!(n != 1, "drop panics");
        }
    }

    let mut ctx = GcContext::with_config(test_config());
    ctx.mutate(|mc| {
        for _ in 0..16 {
            let _ = mc.alloc(Counted);
        }
    });
    let panic = std::panic::catch_unwind(core::panic::AssertUnwindSafe(|| {
        ctx.collect();
    }))
    .expect_err("the drop's panic is resumed");
    assert_eq!(
        panic_message(&*panic),
        "drop panics",
        "the drop's own panic"
    );
    assert_eq!(DROPS.with(Cell::get), 16);
    assert_eq!(ctx.live_count(), 0, "the dead are freed");
}

/// A finalizer that allocates panics: the collection completes, then the
/// panic resumes, and the heap stays sound.
#[test]
#[cfg(feature = "std")]
fn a_finalizer_that_allocates_panics_after_the_collection() {
    thread_local! {
        static MC: Cell<*const MutationContext<'static>> = const { Cell::new(core::ptr::null()) };
    }
    struct Allocates;
    // SAFETY: no edges.
    unsafe impl Trace for Allocates {
        fn trace(&self, _: &mut Tracer<'_>) {}
    }
    impl Finalize for Allocates {
        fn finalize(&self) {
            // SAFETY: set to the live context's window for the test's run.
            let mc = unsafe { &*MC.with(Cell::get) };
            let _ = mc.alloc(Leaf(42));
        }
    }

    // SAFETY: no handle outlives the context.
    let ctx = unsafe { DetachedContext::with_config(test_config()) };
    MC.with(|c| c.set(ctx.mc()));
    let kept = ctx.mc().root(ctx.mc().alloc(Leaf(7)));
    let _ = ctx.mc().alloc(Allocates);
    let panic = std::panic::catch_unwind(core::panic::AssertUnwindSafe(|| {
        // SAFETY: every live handle is rooted.
        unsafe { ctx.collect_at_safepoint(|_| {}) };
    }))
    .expect_err("allocating in a finalizer panics");
    let message = panic_message(&*panic);
    assert!(
        message.contains("allocation during a collection"),
        "not the allocation guard's panic: {message}"
    );
    assert_eq!(ctx.mc().live_count(), 1, "only the rooted object is left");
    for _ in 0..2 {
        for i in 0..256 {
            let _ = ctx.mc().alloc(Leaf(0xDEAD_0000 + i));
        }
        // SAFETY: every live handle is rooted.
        unsafe { ctx.collect_at_safepoint(|_| {}) };
    }
    assert_eq!(kept.get_detached().0, 7);
    MC.with(|c| c.set(core::ptr::null()));
}

/// Whether this process is the child [`assert_aborts`] spawned.
fn in_abort_child() -> bool {
    std::env::var_os("OSCARS_ABORT_CHILD").is_some()
}

/// Runs `test`, a test of this module that does its work only
/// [`in_abort_child`], in a child process, and asserts that the child
/// aborted on a panic during a collection.
#[cfg(not(miri))]
fn assert_aborts(test: &str) {
    let module = module_path!().split_once("::").expect("crate::module").1;
    let out = std::process::Command::new(std::env::current_exe().expect("test binary"))
        .args([
            &format!("{module}::{test}"),
            "--exact",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("OSCARS_ABORT_CHILD", "1")
        .output()
        .expect("spawn the test binary");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("a panic unwound out of a collection"),
        "no abort guard in: {stderr}"
    );
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(out.status.signal(), Some(6), "not SIGABRT: {stderr}");
    }
    #[cfg(not(unix))]
    assert!(!out.status.success());
}

/// Tracing a `GcRefCell` whose `RefMut` was leaked panics while marking.
#[test]
fn a_panic_while_marking_aborts_child() {
    if !in_abort_child() {
        return;
    }
    let mut ctx = GcContext::with_config(test_config());
    let _cell = ctx.mutate(|mc| {
        let cell = mc.alloc(GcRefCell::new(None));
        core::mem::forget(cell.write().borrow_mut());
        mc.root_persistent::<KeeperFamily>(cell)
    });
    ctx.collect();
}

/// A panic while marking would leave marks set that the next collection
/// trusts, freeing what only the marked objects reach: it aborts instead.
#[test]
#[cfg_attr(
    miri,
    ignore = "spawns a child process to observe an abort; Miri cannot spawn processes"
)]
fn a_panic_while_marking_aborts() {
    #[cfg(not(miri))]
    assert_aborts("a_panic_while_marking_aborts_child");
}

#[test]
#[cfg(not(feature = "std"))]
fn without_std_a_panicking_finalizer_aborts_child() {
    struct Panics;
    // SAFETY: no edges.
    unsafe impl Trace for Panics {
        fn trace(&self, _: &mut Tracer<'_>) {}
    }
    impl Finalize for Panics {
        fn finalize(&self) {
            panic!("finalizer panics");
        }
    }

    if !in_abort_child() {
        return;
    }
    let mut ctx = GcContext::with_config(test_config());
    ctx.mutate(|mc| {
        let _ = mc.alloc(Panics);
    });
    ctx.collect();
}

/// Without `std` nothing can be caught, so a panicking finalizer aborts.
#[test]
#[cfg(not(feature = "std"))]
#[cfg_attr(
    miri,
    ignore = "spawns a child process to observe an abort; Miri cannot spawn processes"
)]
fn without_std_a_panicking_finalizer_aborts() {
    #[cfg(not(miri))]
    assert_aborts("without_std_a_panicking_finalizer_aborts_child");
}
