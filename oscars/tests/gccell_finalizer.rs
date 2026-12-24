//! A `GcCell`'s value is finalized as a copy, so a finalizer that replaces
//! the cell's value through a `Gc` to its owner leaves the `&self` it runs
//! on intact.
//!
//! Run under Miri too:
//! `cargo +nightly miri test --features windowed --test gccell_finalizer`.

macro_rules! gccell_finalizer {
    ($m:ident, $feat:literal) => {
        #[cfg(feature = $feat)]
        mod $m {
            use core::cell::Cell;
            use core::hint::black_box;
            use oscars::$m::{DetachedContext, Finalize, Gc, GcCell, GcConfig, Trace};

            thread_local! {
                static SEEN: Cell<Option<u64>> = const { Cell::new(None) };
            }

            #[derive(Trace)]
            struct Inner {
                n: u64,
                back: Option<Gc<'static, Outer>>,
            }

            impl Finalize for Inner {
                fn finalize(&self) {
                    if let Some(outer) = self.back {
                        oscars::field!(outer.write(), Outer, cell).set(Inner { n: 2, back: None });
                        SEEN.with(|s| s.set(Some(black_box(self.n))));
                    }
                }
            }

            #[derive(Trace, Finalize)]
            struct Outer {
                cell: GcCell<Inner>,
            }

            #[test]
            fn a_finalizer_replacing_its_own_cell_runs_on_a_copy() {
                // SAFETY: test-only; no handle outlives the context.
                let ctx = unsafe { DetachedContext::with_config(GcConfig::default()) };
                let mc = ctx.mc();
                let outer = mc.alloc(Outer {
                    cell: GcCell::new(Inner { n: 0, back: None }),
                });
                oscars::field!(outer.write(), Outer, cell).set(Inner {
                    n: 1,
                    back: Some(outer),
                });
                // SAFETY: nothing is rooted, and no handle is used after.
                unsafe { ctx.collect_at_safepoint(|_| {}) };
                assert_eq!(SEEN.with(Cell::get), Some(1));
            }

            #[derive(Trace)]
            struct Owning {
                s: String,
            }

            impl Finalize for Owning {
                fn finalize(&self) {
                    black_box(&self.s);
                }
            }

            #[derive(Trace, Finalize)]
            struct OwningOuter {
                cell: GcCell<Owning>,
            }

            /// A copy of a value with drop glue would share what it owns
            /// with the cell, so such a value cannot be finalized.
            #[test]
            #[should_panic(expected = "cannot finalize a value with drop glue")]
            fn a_gccell_rejects_a_finalized_value_with_drop_glue() {
                // SAFETY: test-only; no handle outlives the context.
                let ctx = unsafe { DetachedContext::with_config(GcConfig::default()) };
                let _ = ctx.mc().alloc(OwningOuter {
                    cell: GcCell::new(Owning {
                        s: String::from("owned"),
                    }),
                });
            }
        }
    };
}

gccell_finalizer!(windowed, "windowed");
