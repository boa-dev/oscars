//! The rooting model of the `windowed` collector.
//!
//! One root source: the explicit root table. There is no reference counting
//! and no `trace_non_roots` inference, because collection cannot happen
//! inside a mutation window.

use oscars::collectors::windowed::{CollectTrigger, Finalize, GcContext, Rootable, Trace, Tracer};
use std::cell::Cell;
use std::num::NonZeroUsize;
use std::rc::Rc;

struct Payload {
    tag: &'static str,
    drops: Rc<Cell<u32>>,
}

// SAFETY: contains no `Gc`.
unsafe impl Trace for Payload {
    fn trace(&self, _: &mut Tracer<'_>) {}
}
impl Finalize for Payload {}
impl Drop for Payload {
    fn drop(&mut self) {
        self.drops.set(self.drops.get() + 1);
    }
}

enum PayloadFamily {}
impl Rootable for PayloadFamily {
    type Branded<'gc> = Payload;
}

fn payload(tag: &'static str, drops: &Rc<Cell<u32>>) -> Payload {
    Payload {
        tag,
        drops: Rc::clone(drops),
    }
}

// ---------------------------------------------------------------------------
// Persistent roots
// ---------------------------------------------------------------------------

#[test]
fn root_survives_across_windows_and_collections() {
    let drops = Rc::new(Cell::new(0));
    let mut ctx = GcContext::default();
    let root =
        ctx.mutate(|mc| mc.root_persistent::<PayloadFamily>(mc.alloc(payload("pinned", &drops))));

    ctx.collect_compacting();
    ctx.collect_compacting();

    ctx.mutate(|mc| assert_eq!(root.fetch(&mc).tag, "pinned"));
    assert_eq!(drops.get(), 0);
}

#[test]
fn dropping_the_root_releases_the_object() {
    let drops = Rc::new(Cell::new(0));
    let mut ctx = GcContext::default();
    let root = ctx
        .mutate(|mc| mc.root_persistent::<PayloadFamily>(mc.alloc(payload("transient", &drops))));
    ctx.collect_compacting();
    assert_eq!(drops.get(), 0);

    drop(root);
    ctx.collect_compacting();
    assert_eq!(
        drops.get(),
        1,
        "dropping the last root makes it collectable"
    );
}

#[test]
fn a_cloned_root_keeps_the_object_until_the_last_clone_drops() {
    let drops = Rc::new(Cell::new(0));
    let mut ctx = GcContext::default();
    let first =
        ctx.mutate(|mc| mc.root_persistent::<PayloadFamily>(mc.alloc(payload("shared", &drops))));
    let second = first.clone();

    drop(first);
    ctx.collect_compacting();
    assert_eq!(drops.get(), 0, "alive while one root remains");

    drop(second);
    ctx.collect_compacting();
    assert_eq!(drops.get(), 1, "dead once the last root goes");
}

#[test]
fn every_dropped_root_unregisters() {
    const ROOTS: usize = 3;
    let drops = Rc::new(Cell::new(0));
    let ctx = GcContext::default();
    let roots: Vec<_> = (0..ROOTS)
        .map(|_| {
            ctx.mutate(|mc| mc.root_persistent::<PayloadFamily>(mc.alloc(payload("churn", &drops))))
        })
        .collect();
    assert_eq!(
        ctx.root_count(),
        ROOTS,
        "precondition: each root registered"
    );

    drop(roots);
    assert_eq!(ctx.root_count(), 0, "a dropped root stayed registered");
}

/// Roots are the only root source: an unrooted object in a later window does
/// not keep anything else alive, and does not disturb existing roots.
#[test]
fn explicit_roots_are_the_only_root_source() {
    let drops = Rc::new(Cell::new(0));
    let mut ctx = GcContext::default();
    let root =
        ctx.mutate(|mc| mc.root_persistent::<PayloadFamily>(mc.alloc(payload("pinned", &drops))));

    ctx.mutate(|mc| {
        let _ = mc.alloc(payload("garbage", &drops));
    });
    ctx.collect_compacting();

    assert_eq!(drops.get(), 1, "only the unrooted value was reclaimed");
    ctx.mutate(|mc| assert_eq!(root.fetch(&mc).tag, "pinned"));
}

// ---------------------------------------------------------------------------
// Safepoints - how a free-standing `force_collect()` maps onto this API
// ---------------------------------------------------------------------------

/// Boa calls `boa_gc::force_collect()` from arbitrary points. Collection
/// cannot happen inside a mutation window here, so such a call becomes a
/// *request* serviced at the next safepoint.
///
/// Every `force_collect` call site on `dev/oscars-gc` is either a test or the
/// CLI debug command, and all of them already hold `&mut Context` — so they
/// can equally call `collect()` directly. This pins the deferred path, which
/// is the one that works from inside engine code.
#[test]
fn force_collect_maps_onto_request_plus_safepoint() {
    let drops = Rc::new(Cell::new(0));
    let mut ctx = GcContext::default();

    ctx.mutate(|mc| {
        let _ = mc.alloc(payload("garbage", &drops));
        // stand-in for `boa_gc::force_collect()` deep inside engine code
        mc.request_collect();
        assert_eq!(drops.get(), 0, "cannot collect mid-window");
    });

    assert!(ctx.safepoint());
    assert_eq!(drops.get(), 1);
}

/// An interpreter loop: one mutation window per instruction, a safepoint
/// between them. Memory must stay bounded while a root survives throughout.
#[test]
fn interpreter_loop_with_safepoints_stays_bounded() {
    let drops = Rc::new(Cell::new(0));
    let mut ctx = GcContext::default();
    // Bytes: at most a few dozen payloads between collections.
    ctx.set_collect_trigger(CollectTrigger::EveryBytes(NonZeroUsize::new(1024).unwrap()));

    let root =
        ctx.mutate(|mc| mc.root_persistent::<PayloadFamily>(mc.alloc(payload("globals", &drops))));

    for _ in 0..200 {
        // one "instruction": allocate some short-lived values
        ctx.mutate(|mc| {
            for _ in 0..16 {
                let _ = mc.alloc(payload("temp", &drops));
            }
        });
        // the safepoint between windows
        ctx.safepoint();
    }

    assert!(ctx.collections() > 0, "the loop collected along the way");
    ctx.mutate(|mc| {
        assert_eq!(root.fetch(&mc).tag, "globals", "root survived the loop");
    });
    assert!(
        ctx.live_count() < 64,
        "heap stayed bounded, {} live after 3200 allocations",
        ctx.live_count()
    );
}
