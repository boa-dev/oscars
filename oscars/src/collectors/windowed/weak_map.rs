//! `WeakMap` and `WeakSet` over the ephemeron primitive.
//!
//! These back the ECMAScript builtins of the same names. The distinction
//! matters:
//!
//! - [`WeakMap`] stores ephemerons, so a value is retained only while its key
//!   is reachable — including when the value refers back to its own key.
//! - [`WeakSet`] has no values, so it needs no ephemeron: a plain weak
//!   reference per member is both sufficient and cheaper.
//!
//! Both are keyed by the key's [`Gc::identity`], not its address: identity is
//! unique per allocation and survives relocation, so an entry can neither go
//! stale when its key moves nor collide with a later object that reuses a
//! dead key's slot. Dead entries linger until `prune`.
//!
//! Mutation (`insert`, `add`, `remove`, `prune`) is on `Write<WeakMap>` and
//! `Write<WeakSet>`, as a generational collector's barrier needs: reach it
//! through `Gc::write`. Here the barrier is a no-op.

use core::cell::RefCell;

use hashbrown::HashMap;

use super::MutationContext;
use super::gc::Gc;
use super::weak::{Ephemeron, Weak};
use super::{Finalize, ObjectId, Relocator, Trace, Tracer, Write};

/// A map whose entries vanish when their key is collected.
///
/// Allocate it like any other value (`mc.alloc(WeakMap::new())`) and keep the
/// handle reachable; entries do not keep their keys alive.
pub struct WeakMap<'gc, K: ?Sized, V> {
    entries: RefCell<HashMap<ObjectId, Gc<'gc, Ephemeron<'gc, K, V>>>>,
}

impl<'gc, K: ?Sized, V> Default for WeakMap<'gc, K, V> {
    fn default() -> Self {
        Self::new()
    }
}

impl<'gc, K: ?Sized, V> WeakMap<'gc, K, V> {
    #[must_use]
    pub fn new() -> Self {
        Self {
            entries: RefCell::new(HashMap::new()),
        }
    }

    /// Number of entries, including any not yet pruned.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.borrow().len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl<'gc, K: Trace + Finalize + ?Sized, V: Trace + Finalize> Write<WeakMap<'gc, K, V>> {
    /// Associates `value` with `key`, replacing any previous entry.
    pub fn insert(&self, mc: &MutationContext<'gc>, key: Gc<'gc, K>, value: V) {
        let eph = mc.alloc_ephemeron(key, value);
        self.entries.borrow_mut().insert(key.identity(), eph);
    }

    /// Removes `key`, returning whether an entry was present.
    pub fn remove(&self, _mc: &MutationContext<'gc>, key: Gc<'gc, K>) -> bool {
        self.entries.borrow_mut().remove(&key.identity()).is_some()
    }

    /// Drops entries whose keys have been collected.
    ///
    /// A live key never finds a dead entry, so this only reclaims memory.
    /// Call it after a collection.
    pub fn prune(&self, mc: &MutationContext<'gc>) {
        self.entries.borrow_mut().retain(|_, eph| eph.is_alive(mc));
    }
}

impl<'gc, K: Trace + Finalize + ?Sized, V: Trace + Finalize> WeakMap<'gc, K, V> {
    /// Looks up `key`.
    #[must_use]
    pub fn get(&self, mc: &MutationContext<'gc>, key: Gc<'gc, K>) -> Option<V>
    where
        V: Clone,
    {
        let eph = *self.entries.borrow().get(&key.identity())?;
        eph.value(mc).cloned()
    }

    /// Whether `key` has an entry.
    #[must_use]
    pub fn contains_key(&self, _mc: &MutationContext<'gc>, key: Gc<'gc, K>) -> bool {
        self.entries.borrow().contains_key(&key.identity())
    }

    /// Number of entries whose key is still alive.
    #[must_use]
    pub fn live_len(&self, mc: &MutationContext<'gc>) -> usize {
        self.entries
            .borrow()
            .values()
            .filter(|eph| eph.is_alive(mc))
            .count()
    }
}

// SAFETY: the ephemerons are ordinary strong edges, relocated in place; each
// ephemeron's own `Trace` is what withholds its key and value.
unsafe impl<K: ?Sized, V> Trace for WeakMap<'_, K, V> {
    fn trace(&self, tracer: &mut Tracer<'_>) {
        for eph in self.entries.borrow().values() {
            tracer.visit(eph);
        }
    }

    fn is_relocatable(&self) -> bool {
        true
    }

    fn relocate(&mut self, relocator: &mut Relocator<'_>) {
        for eph in self.entries.get_mut().values_mut() {
            relocator.relocate(eph);
        }
    }

    /// The ephemerons are separate objects, finalized on their own.
    fn needs_finalize() -> bool {
        false
    }
}
impl<K: ?Sized, V> Finalize for WeakMap<'_, K, V> {
    fn custom() -> bool {
        false
    }
}

impl<K: ?Sized, V> core::fmt::Debug for WeakMap<'_, K, V> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("WeakMap").field("len", &self.len()).finish()
    }
}

/// A set whose members vanish when collected.
///
/// Deliberately **not** `WeakMap<K, ()>`: with no value there is nothing for
/// an ephemeron to gate, so a plain [`Weak`] per member is both sufficient
/// and avoids allocating an ephemeron object per entry.
pub struct WeakSet<'gc, K: ?Sized> {
    members: RefCell<HashMap<ObjectId, Weak<'gc, K>>>,
}

impl<'gc, K: ?Sized> Default for WeakSet<'gc, K> {
    fn default() -> Self {
        Self::new()
    }
}

impl<'gc, K: ?Sized> WeakSet<'gc, K> {
    #[must_use]
    pub fn new() -> Self {
        Self {
            members: RefCell::new(HashMap::new()),
        }
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.members.borrow().len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl<'gc, K: Trace + Finalize + ?Sized> Write<WeakSet<'gc, K>> {
    /// Adds `key` as a member.
    pub fn add(&self, mc: &MutationContext<'gc>, key: Gc<'gc, K>) {
        self.members
            .borrow_mut()
            .insert(key.identity(), mc.downgrade(key));
    }

    /// Removes `key`, returning whether it was a member.
    pub fn remove(&self, _mc: &MutationContext<'gc>, key: Gc<'gc, K>) -> bool {
        self.members.borrow_mut().remove(&key.identity()).is_some()
    }

    /// Drops members that have been collected.
    pub fn prune(&self, mc: &MutationContext<'gc>) {
        self.members.borrow_mut().retain(|_, w| w.is_upgradable(mc));
    }
}

impl<'gc, K: Trace + Finalize + ?Sized> WeakSet<'gc, K> {
    #[must_use]
    pub fn contains(&self, _mc: &MutationContext<'gc>, key: Gc<'gc, K>) -> bool {
        self.members.borrow().contains_key(&key.identity())
    }

    #[must_use]
    pub fn live_len(&self, mc: &MutationContext<'gc>) -> usize {
        self.members
            .borrow()
            .values()
            .filter(|w| w.is_upgradable(mc))
            .count()
    }
}

// SAFETY: membership is weak by construction, so there are no edges to visit.
unsafe impl<K: ?Sized> Trace for WeakSet<'_, K> {
    fn trace(&self, _: &mut Tracer<'_>) {}

    fn is_relocatable(&self) -> bool {
        true
    }

    fn needs_finalize() -> bool {
        false
    }
}
impl<K: ?Sized> Finalize for WeakSet<'_, K> {
    fn custom() -> bool {
        false
    }
}

impl<K: ?Sized> core::fmt::Debug for WeakSet<'_, K> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("WeakSet").field("len", &self.len()).finish()
    }
}
