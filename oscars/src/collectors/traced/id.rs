//! The two ids a handle carries: which context ([`HeapId`]) and which
//! allocation in it ([`ObjectId`]).

use core::cell::Cell;
use core::num::NonZeroU64;
use core::sync::atomic::{AtomicU64, Ordering};

/// A context's id, unique per process.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct HeapId(NonZeroU64);

impl HeapId {
    /// A fresh id, never handed out before in this process.
    pub(crate) fn fresh() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        Self(NonZeroU64::new(id).expect("heap id space exhausted"))
    }
}

/// An allocation's identity: unique per allocation in its context, never
/// reused, and unchanged when the collector relocates the object.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct ObjectId(u64);

impl ObjectId {
    /// Written over a released slot's id.
    pub(crate) const FREED: Self = Self(u64::MAX);
    /// Written over the id of a slot whose object compaction moved, when a
    /// poison mode keeps the old slot mapped.
    pub(crate) const MOVED: Self = Self(u64::MAX - 1);

    /// Freed or moved away: the slot no longer holds a live object.
    #[inline]
    pub(crate) fn is_dead(self) -> bool {
        self >= Self::MOVED
    }

    /// The raw value, for `heap-stats`' generation arithmetic.
    #[cfg(feature = "heap-stats")]
    pub(crate) fn raw(self) -> u64 {
        self.0
    }
}

/// Hands out a context's [`ObjectId`]s in allocation order.
#[derive(Default)]
pub(crate) struct IdCounter(Cell<u64>);

impl IdCounter {
    /// The next id, claimed.
    ///
    /// # Panics
    /// Once the ids below the dead sentinels are used up.
    #[inline]
    pub(crate) fn claim(&self) -> ObjectId {
        self.try_claim().expect("allocation id space exhausted")
    }

    /// The next id, claimed; `None` once the ids below the dead sentinels
    /// are used up.
    #[inline]
    pub(crate) fn try_claim(&self) -> Option<ObjectId> {
        let id = self.peek();
        if id.is_dead() {
            return None;
        }
        self.0.set(id.0 + 1);
        Some(id)
    }

    /// The id the next allocation gets, unclaimed.
    #[inline]
    pub(crate) fn peek(&self) -> ObjectId {
        ObjectId(self.0.get())
    }
}
