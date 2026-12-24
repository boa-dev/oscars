//! Byte pacing: how much the mutator may allocate before `windowed` requests
//! its next collection.
//!
//! Allocations are charged the bytes they occupy, header included: the slot
//! size on `mempool3`, the size rounded up to the granule on Immix. A
//! collection is requested once [`HEAP_LIMIT_FLOOR`] bytes have been charged
//! since the previous one.

use core::cell::Cell;

/// The bytes that may be charged between collections, so that a tiny heap
/// does not collect after every few allocations.
pub(crate) const HEAP_LIMIT_FLOOR: usize = 1 << 20;

/// Bytes charged since the last collection, against the allowance that
/// requests the next. Shared by a context and its windows.
pub(crate) struct Allowance {
    charged: Cell<usize>,
    limit: Cell<usize>,
}

impl Allowance {
    pub(crate) fn new(limit: usize) -> Self {
        Self {
            charged: Cell::new(0),
            limit: Cell::new(limit),
        }
    }

    /// Charges `bytes`; whether the allowance is used up.
    #[inline(always)]
    pub(crate) fn charge(&self, bytes: usize) -> bool {
        // Cannot overflow: nothing is freed between collections, so every
        // byte charged since the last one is still heap.
        let charged = self.charged.get() + bytes;
        self.charged.set(charged);
        charged >= self.limit.get()
    }

    /// Bytes charged since the last collection.
    #[cfg(test)]
    pub(crate) fn charged(&self) -> usize {
        self.charged.get()
    }

    /// Starts a cycle that may charge `limit` bytes.
    pub(crate) fn restart(&self, limit: usize) {
        self.charged.set(0);
        self.limit.set(limit);
    }
}
