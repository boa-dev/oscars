//! Weak references and ephemerons.
//!
//! An **ephemeron** is a key/value pair whose value is reachable only if the
//! key is *independently* reachable. Tracing the value from the ephemeron
//! would make the key reachable from its own value, so a `WeakMap` built that
//! way leaks every entry whose value refers back to its key — the
//! self-reference `WeakMap` exists to tolerate.
//!
//! This is what ECMAScript `WeakMap`, `WeakSet` and `FinalizationRegistry`
//! require. `gc-arena` has `GcWeak` but no ephemerons, which is why it cannot
//! host a JS engine unmodified.
//!
//! ## Why liveness goes through a table
//!
//! Weak liveness must never dereference the heap. An empty slab is released
//! to the OS by `Heap::drop_empty_pools`, so a `Weak` holding a raw pointer into
//! it would read freed memory — real UB, caught by Miri. Instead each
//! weakly-referenced object gets one entry in the context's weak table, which
//! the sweep clears while the heap is still mapped. A `Weak` holds only an
//! index.

use core::marker::PhantomData;

use super::gc::{Gc, GcBox};
use super::{Finalize, MutationContext, Relocator, Rootable, Trace, Tracer};
use crate::collectors::traced::mark::EphemeronOps;
use crate::collectors::traced::weak_table::{ContextKey, WeakTable};

/// A window-scoped reference that does not keep its referent alive.
pub struct Weak<'gc, T: ?Sized> {
    pub(crate) key: ContextKey,
    pub(crate) _marker: PhantomData<(&'gc (), *const T)>,
}

/// Two weak handles are equal when they name the same slot, whether or not
/// the referent is still alive.
impl<T: ?Sized> PartialEq for Weak<'_, T> {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key
    }
}
impl<T: ?Sized> Eq for Weak<'_, T> {}

impl<T: ?Sized> Clone for Weak<'_, T> {
    #[inline]
    fn clone(&self) -> Self {
        *self
    }
}
impl<T: ?Sized> Copy for Weak<'_, T> {}

impl<'gc, T: ?Sized> Weak<'gc, T> {
    /// Whether the referent is still alive, so [`upgrade`](Self::upgrade)
    /// succeeds.
    ///
    /// # Panics
    /// As [`upgrade`](Self::upgrade).
    #[inline]
    #[must_use]
    pub fn is_upgradable(self, mc: &MutationContext<'gc>) -> bool {
        self.key.get_in(mc, "Weak").is_some()
    }

    /// Upgrades to a strong handle, or `None` if the referent is gone.
    ///
    /// # Panics
    ///
    /// If `mc` belongs to a different context, which only two detached
    /// windows, both `'static`, can mix.
    #[inline]
    #[must_use]
    pub fn upgrade(self, mc: &MutationContext<'gc>) -> Option<Gc<'gc, T>>
    where
        T: Sized,
    {
        self.key
            .get_in(mc, "Weak")
            .map(|ptr| Gc::from_ptr(ptr.cast::<GcBox<T>>()))
    }
}

// SAFETY: a weak reference is not an edge; tracing it would defeat its
// purpose. Reachability of the referent is decided elsewhere, and the weak
// table entry it names is retargeted by the collector, not through here.
unsafe impl<T: ?Sized> Trace for Weak<'_, T> {
    #[inline]
    fn trace(&self, _: &mut Tracer<'_>) {}

    #[inline]
    fn is_relocatable(&self) -> bool {
        true
    }

    #[inline]
    fn needs_finalize() -> bool {
        false
    }
}
impl<T: ?Sized> Finalize for Weak<'_, T> {
    fn custom() -> bool {
        false
    }
}

impl<T: ?Sized> core::fmt::Debug for Weak<'_, T> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Weak").field("key", &self.key).finish()
    }
}

/// A weak reference that outlives its mutation window.
///
/// Same relationship to [`Weak`] as [`PersistentRoot`](super::PersistentRoot)
/// has to [`Gc`]: it names no lifetime, so an embedder can hold one in a
/// plain struct. This is the shape Boa's `WeakGc<T>` needs. It registers an
/// entry but retains nothing, so it is `Copy` with no `Drop`.
pub struct PersistentWeak<F: Rootable> {
    key: ContextKey,
    _marker: PhantomData<F>,
}

impl<F: Rootable> Clone for PersistentWeak<F> {
    #[inline]
    fn clone(&self) -> Self {
        *self
    }
}
impl<F: Rootable> Copy for PersistentWeak<F> {}

impl<F: Rootable> PersistentWeak<F> {
    #[inline]
    pub(crate) fn new(key: ContextKey) -> Self {
        Self {
            key,
            _marker: PhantomData,
        }
    }

    /// Whether the referent is still alive.
    #[inline]
    #[must_use]
    pub fn is_alive(self, mc: &MutationContext<'_>) -> bool {
        self.key.get_in(mc, "PersistentWeak").is_some()
    }

    /// Upgrades inside a window of the owning context.
    ///
    /// # Panics
    ///
    /// If `mc` belongs to a different context.
    #[inline]
    pub fn upgrade<'gc>(self, mc: &MutationContext<'gc>) -> Option<Gc<'gc, F::Branded<'gc>>> {
        self.key
            .get_in(mc, "PersistentWeak")
            .map(|ptr| Gc::from_ptr(ptr.cast::<GcBox<F::Branded<'gc>>>()))
    }
}

impl<F: Rootable> core::fmt::Debug for PersistentWeak<F> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("PersistentWeak")
            .field("key", &self.key)
            .finish()
    }
}

/// A key/value pair whose value is retained only while the key is reachable.
///
/// Allocate with
/// [`MutationContext::alloc_ephemeron`](super::MutationContext::alloc_ephemeron),
/// which registers it with the collector's fixpoint pass. The collection
/// that finds the key dead finalizes and drops the value, even though the
/// ephemeron itself survives; from then on it holds none.
pub struct Ephemeron<'gc, K: ?Sized, V> {
    pub(crate) key: Weak<'gc, K>,
    /// Held inline rather than as a `Gc<V>`: engine values (a `JsValue`)
    /// already carry their own handles, and forcing an extra indirection
    /// would allocate a box per entry. `None` once the key died.
    pub(crate) value: Option<V>,
}

impl<'gc, K: ?Sized, V> Ephemeron<'gc, K, V> {
    /// The key, if it is still alive.
    #[inline]
    #[must_use]
    pub fn key(&self, mc: &MutationContext<'gc>) -> Option<Gc<'gc, K>>
    where
        K: Sized,
    {
        self.key.upgrade(mc)
    }

    /// The value, `None` once the key has died. Matches `WeakMap` lookup.
    #[inline]
    #[must_use]
    pub fn value(&self, _mc: &MutationContext<'gc>) -> Option<&V> {
        self.value.as_ref()
    }

    /// Whether the key is still reachable.
    #[inline]
    #[must_use]
    pub fn is_alive(&self, mc: &MutationContext<'gc>) -> bool {
        self.key.is_upgradable(mc)
    }
}

// SAFETY: deliberately traces NEITHER field.
//
// The key is weak by definition. The value must not be marked here either —
// that is the whole ephemeron rule, applied by the collector's fixpoint pass
// only once the key is known reachable. That pass traces the value with
// `trace_child`, so `relocate` relocating it with `relocate_child` matches.
//
// The value is owned inline, so its finalizer runs with the ephemeron's,
// unless the key died first (`ops_for`).
unsafe impl<K: ?Sized, V: Trace> Trace for Ephemeron<'_, K, V> {
    #[inline]
    fn trace(&self, _: &mut Tracer<'_>) {}

    #[inline]
    fn is_relocatable(&self) -> bool {
        true
    }

    #[inline]
    fn relocate(&mut self, relocator: &mut Relocator<'_>) {
        relocator.relocate_child(&mut self.value);
    }

    #[inline]
    fn run_finalizer(&self) {
        self.finalize_fields();
    }

    #[inline]
    fn finalize_fields(&self) {
        self.value.run_finalizer();
    }

    #[inline]
    fn needs_finalize() -> bool {
        V::needs_finalize()
    }
}
impl<K: ?Sized, V> Finalize for Ephemeron<'_, K, V> {
    fn custom() -> bool {
        false
    }
}

impl<'gc, K: ?Sized, V> Ephemeron<'gc, K, V> {
    /// Whether the value is still held: false once the key has died.
    #[inline]
    #[must_use]
    pub fn has_value(&self, _mc: &MutationContext<'gc>) -> bool {
        self.value.is_some()
    }
}

/// Whether the key is marked, so reachable once marking is done.
fn key_marked<K: ?Sized>(key: &Weak<'_, K>, weaks: &WeakTable) -> bool {
    weaks.get(key.key.key).is_some_and(|ptr| {
        // SAFETY: the table only holds live objects.
        unsafe { (*ptr.cast::<GcBox<()>>().as_ptr()).header.marked.get() }
    })
}

/// The collector's operations on a concrete `Ephemeron<K, V>`: the fixpoint
/// probe, and taking the value once the key has died.
pub(crate) fn ops_for<K: ?Sized, V: Trace>() -> &'static EphemeronOps {
    trait HasOps {
        const OPS: EphemeronOps;
    }
    // SAFETY (every op): the caller passes a live `Ephemeron<K, V>`
    // registered with these ops.
    impl<K: ?Sized, V: Trace> HasOps for Ephemeron<'_, K, V> {
        const OPS: EphemeronOps = EphemeronOps {
            probe: |ptr, weaks, tracer| {
                // SAFETY: see above.
                let eph = unsafe { &(*ptr.cast::<GcBox<Ephemeron<'_, K, V>>>().as_ptr()).value };
                if key_marked(&eph.key, weaks) {
                    tracer.trace_child(&eph.value);
                }
            },
            key: |ptr, weaks| {
                // SAFETY: see above.
                let eph = unsafe { &(*ptr.cast::<GcBox<Ephemeron<'_, K, V>>>().as_ptr()).value };
                weaks.get(eph.key.key.key)
            },
            key_died: |ptr, weaks| {
                // SAFETY: see above.
                let eph = unsafe { &(*ptr.cast::<GcBox<Ephemeron<'_, K, V>>>().as_ptr()).value };
                eph.value.is_some() && !key_marked(&eph.key, weaks)
            },
            finalize_value: |ptr| {
                // SAFETY: see above.
                let eph = unsafe { &(*ptr.cast::<GcBox<Ephemeron<'_, K, V>>>().as_ptr()).value };
                eph.value.run_finalizer();
            },
            drop_value: |ptr| {
                // SAFETY: see above; nothing borrows the ephemeron.
                let eph =
                    unsafe { &mut (*ptr.cast::<GcBox<Ephemeron<'_, K, V>>>().as_ptr()).value };
                eph.value = None;
            },
        };
    }
    &<Ephemeron<'_, K, V> as HasOps>::OPS
}
