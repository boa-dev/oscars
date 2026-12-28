//! Model of Boa's `RootScope::with_rooted` (`core/engine/src/vm/roots.rs`):
//! the local is registered on the root stack as a `Slot`, an `UnsafeCell`
//! the collector reads whenever JS runs, and `f` gets `&Slot<T>`. Each test
//! collects inside `f` after one of the writes Boa's callers make: `replace`,
//! `with_mut`, a copy stepped and stored back (the iterator helpers), and the
//! generator's stack `swap` under a guard that swaps back on unwind.
//!
//! `Slot` replaced handing `f` a `&mut T` the collector then read around,
//! through a pointer not derived from it: undefined behaviour under both
//! Stacked and Tree Borrows. Run under Miri with both models:
//! `cargo +nightly miri test --features windowed --test with_rooted_slot`,
//! then again with `MIRIFLAGS=-Zmiri-tree-borrows`.

macro_rules! with_rooted_slot {
    ($m:ident, $cfg:meta) => {
        #[cfg($cfg)]
        mod $m {
            use core::cell::UnsafeCell;
            use core::ptr::{self, NonNull};
            use oscars::$m::{DetachedContext, Finalize, Gc, GcConfig, Poison, Trace, Tracer};

            #[derive(Trace, Finalize)]
            struct Leaf {
                tag: u64,
            }

            /// Boa's `RootStack`, reduced to the slots `with_rooted` registers.
            struct Roots {
                in_place: UnsafeCell<Vec<NonNull<dyn Trace + 'static>>>,
            }

            impl Roots {
                fn new() -> Self {
                    Self {
                        in_place: UnsafeCell::new(Vec::new()),
                    }
                }

                fn trace(&self, tracer: &mut Tracer<'_>) {
                    // SAFETY: as Boa's `RootStack::trace`.
                    let in_place = unsafe { &*self.in_place.get() };
                    tracer.pinned(|tracer| {
                        for local in in_place {
                            // SAFETY: `with_rooted` keeps each slot borrowed
                            // while it is registered.
                            tracer.trace_child(unsafe { local.as_ref() });
                        }
                    });
                }
            }

            /// Boa's `Slot`.
            #[repr(transparent)]
            struct Slot<T>(UnsafeCell<T>);

            impl<T> Slot<T> {
                fn from_mut(value: &mut T) -> &Self {
                    // SAFETY: as Boa's `Slot::from_mut`.
                    unsafe { &*ptr::from_ref(UnsafeCell::from_mut(value)).cast::<Self>() }
                }

                fn replace(&self, value: T) -> T {
                    // SAFETY: as Boa's `Slot::replace`.
                    unsafe { core::mem::replace(&mut *self.0.get(), value) }
                }

                fn swap(&self, other: &mut T) {
                    // SAFETY: as Boa's `Slot::swap`.
                    unsafe { ptr::swap(self.0.get(), other) }
                }

                fn with_mut<R>(&self, f: impl FnOnce(&mut T) -> R + 'static) -> R {
                    // SAFETY: as Boa's `Slot::with_mut`.
                    f(unsafe { &mut *self.0.get() })
                }

                fn get(&self) -> T
                where
                    T: Clone,
                {
                    // SAFETY: as Boa's `Slot::get`.
                    unsafe { (*self.0.get()).clone() }
                }
            }

            // SAFETY: as Boa's `Trace for Slot`.
            unsafe impl<T: Trace> Trace for Slot<T> {
                fn trace(&self, tracer: &mut Tracer<'_>) {
                    // SAFETY: no accessor borrows the slot across a collection.
                    tracer.trace_child(unsafe { &*self.0.get() });
                }
            }

            /// Boa's `with_rooted`, the scope's truncation reduced to a pop.
            fn with_rooted<T: Trace + 'static, R>(
                roots: &Roots,
                value: &mut T,
                f: impl FnOnce(&Slot<T>) -> R,
            ) -> R {
                let slot = Slot::from_mut(value);
                let local: &(dyn Trace + 'static) = slot;
                // SAFETY: as Boa's `RootStack::push_in_place`.
                unsafe { (*roots.in_place.get()).push(NonNull::from(local)) };
                let r = f(slot);
                // SAFETY: as above.
                unsafe { (*roots.in_place.get()).pop() };
                r
            }

            /// Freed objects are poisoned, so with `std` and debug assertions
            /// a handle the roots missed panics on use instead of reading a
            /// stale value that still matches.
            fn context() -> DetachedContext {
                let config = GcConfig {
                    poison: Poison::Freed,
                    ..GcConfig::default()
                };
                // SAFETY: test-only; no handle outlives the context.
                unsafe { DetachedContext::with_config(config) }
            }

            #[test]
            fn collection_after_replace_traces_the_new_value() {
                let ctx = context();
                let mc = ctx.mc();
                let roots = Roots::new();
                let mut held: Option<Gc<'static, Leaf>> = Some(mc.alloc(Leaf { tag: 1 }));
                with_rooted(&roots, &mut held, |held| {
                    held.replace(Some(mc.alloc(Leaf { tag: 2 })));
                    // SAFETY: every live handle is reached from `roots`.
                    unsafe { ctx.collect_at_safepoint(|tracer| roots.trace(tracer)) };
                    assert_eq!(held.get().unwrap().tag, 2);
                });
                assert_eq!(held.unwrap().tag, 2);
            }

            #[test]
            fn collection_after_with_mut_traces_what_it_stored() {
                let ctx = context();
                let mc = ctx.mc();
                let roots = Roots::new();
                let mut held: Vec<Gc<'static, Leaf>> = Vec::new();
                with_rooted(&roots, &mut held, |held| {
                    let leaf = mc.alloc(Leaf { tag: 3 });
                    held.with_mut(move |held| held.push(leaf));
                    // SAFETY: every live handle is reached from `roots`.
                    unsafe { ctx.collect_at_safepoint(|tracer| roots.trace(tracer)) };
                    assert_eq!(held.with_mut(|held| held[0].tag), 3);
                });
            }

            #[derive(Clone, Trace, Finalize)]
            struct Step {
                current: Gc<'static, Leaf>,
                counter: u64,
            }

            /// The iterator helpers' shape: a copy, stepped, then stored back
            /// before the next collection.
            #[test]
            fn copy_stored_back_survives_the_next_collection() {
                let ctx = context();
                let mc = ctx.mc();
                let roots = Roots::new();
                let mut state = Step {
                    current: mc.alloc(Leaf { tag: 4 }),
                    counter: 0,
                };
                with_rooted(&roots, &mut state, |state| {
                    let mut copy = state.get();
                    // SAFETY: the copy's handles are the slot's.
                    unsafe { ctx.collect_at_safepoint(|tracer| roots.trace(tracer)) };
                    copy.current = mc.alloc(Leaf {
                        tag: copy.current.tag + 1,
                    });
                    copy.counter += 1;
                    state.replace(copy);
                    // SAFETY: the stepped copy is back in the slot.
                    unsafe { ctx.collect_at_safepoint(|tracer| roots.trace(tracer)) };
                    let step = state.get();
                    assert_eq!((step.current.tag, step.counter), (5, 1));
                });
            }

            /// Boa's `SwappedStack`: the generator's stack installed as the
            /// VM's, the caller's in the slot, swapped back on drop.
            struct Swapped<'a> {
                slot: &'a Slot<Vec<Gc<'static, Leaf>>>,
                vm: &'a mut Vec<Gc<'static, Leaf>>,
            }

            impl Drop for Swapped<'_> {
                fn drop(&mut self) {
                    self.slot.swap(self.vm);
                }
            }

            #[test]
            fn generator_stack_swap_is_undone_on_unwind() {
                let ctx = context();
                let mc = ctx.mc();
                let roots = Roots::new();
                let mut vm: Vec<Gc<'static, Leaf>> = vec![mc.alloc(Leaf { tag: 6 })];
                let mut generator: Vec<Gc<'static, Leaf>> = vec![mc.alloc(Leaf { tag: 7 })];
                let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    with_rooted(&roots, &mut generator, |stack| {
                        stack.swap(&mut vm);
                        let running = Swapped {
                            slot: stack,
                            vm: &mut vm,
                        };
                        running.vm.push(mc.alloc(Leaf { tag: 8 }));
                        // SAFETY: the VM stack is a root, the caller's is in the slot.
                        unsafe {
                            ctx.collect_at_safepoint(|tracer| {
                                roots.trace(tracer);
                                tracer.pinned(|tracer| tracer.trace_child(&*running.vm));
                            });
                        };
                        assert_eq!(running.vm[0].tag, 7);
                        panic!("the generator's body panics");
                    })
                }));
                assert!(unwound.is_err());
                // SAFETY: both stacks are roots again.
                unsafe {
                    ctx.collect_at_safepoint(|tracer| {
                        tracer.pinned(|tracer| {
                            tracer.trace_child(&vm);
                            tracer.trace_child(&generator);
                        });
                    });
                };
                assert_eq!(vm.iter().map(|leaf| leaf.tag).collect::<Vec<_>>(), [6]);
                assert_eq!(
                    generator.iter().map(|leaf| leaf.tag).collect::<Vec<_>>(),
                    [7, 8]
                );
            }
        }
    };
}

with_rooted_slot!(windowed, feature = "windowed");
