//! Compaction leaves a pinned object, which its embedder may be borrowing,
//! and what it points at untouched: running its `relocate` would write
//! through a `&mut` aliasing the borrow.
//!
//! Miri under Stacked Borrows is the only oracle: the pinned object's child
//! does not move, so a wrongly run `relocate` writes nothing and the native
//! asserts pass either way. Only its `&mut` to the borrowed object is wrong,
//! and Tree Borrows accepts a `&mut` that is never written through.
//! Run under Miri:
//! `cargo +nightly miri test --features windowed --test compaction_pinned_borrow`.

macro_rules! pinned_borrow {
    ($m:ident, $cfg:meta) => {
        #[cfg($cfg)]
        mod $m {
            use core::num::NonZeroUsize;
            use oscars::$m::{DetachedContext, Finalize, Gc, GcConfig, GcRefCell, Trace};

            #[derive(Trace, Finalize)]
            struct Leaf {
                tag: u64,
            }

            #[derive(Trace, Finalize)]
            struct Holder {
                child: Gc<'static, Leaf>,
            }

            fn addr<T>(gc: Gc<'static, T>) -> usize {
                Gc::into_raw(gc).as_ptr() as usize
            }

            #[test]
            fn compaction_leaves_a_borrowed_pinned_object_and_its_child_alone() {
                let config = GcConfig {
                    page_size: NonZeroUsize::new(4096).unwrap(),
                    ..GcConfig::default()
                };
                // SAFETY: test-only; no handle outlives the context.
                let ctx = unsafe { DetachedContext::with_config(config) };
                let mc = ctx.mc();
                for _ in 0..100 {
                    let _ = mc.alloc(Leaf { tag: 0 });
                }
                let leaf = mc.alloc(Leaf { tag: 7 });
                // Sparse survivors in several blocks, so there is something
                // to evacuate.
                let mut keep = Vec::new();
                for _ in 0..4 {
                    for _ in 0..1200 {
                        let _ = mc.alloc(Leaf { tag: 0 });
                    }
                    keep.push(mc.root(mc.alloc(Leaf { tag: 1 })));
                }
                let kept_before: Vec<usize> = keep.iter().map(|r| addr(r.get_detached())).collect();
                let root = mc.root(mc.alloc(GcRefCell::new(Holder { child: leaf })));
                let _pin = root.as_handle().pin();
                let holder = root.get_detached();
                let borrow = holder.borrow();
                let child: &Gc<'static, Leaf> = &borrow.child;
                let before = addr(*child);
                // SAFETY: every live handle is rooted or reached from a root.
                unsafe { ctx.collect_at_safepoint_compacting(&mut (), |_| {}) };
                assert_eq!(addr(*child), before, "the pinned object's child moved");
                assert_eq!(child.tag, 7);
                drop(borrow);
                let kept_after: Vec<usize> = keep.iter().map(|r| addr(r.get_detached())).collect();
                assert_ne!(
                    kept_before, kept_after,
                    "precondition: compaction moved objects"
                );
            }
        }
    };
}

// `immix` backs `windowed` with a heap that never moves anything.
pinned_borrow!(windowed, all(feature = "windowed", not(feature = "immix")));
