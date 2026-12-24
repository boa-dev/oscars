//! The weak table: one slot per weakly-referenced object, which `Weak`,
//! `PersistentWeak` and [`TracedRef`](super::TracedRef) reach by
//! [`WeakKey`].
//!
//! Weak liveness must never dereference the heap: a released page or block
//! would be freed memory. The sweep clears an object's slot while the heap
//! is still mapped, so a handle only ever reads this table.

use core::cell::{Cell, RefCell};
use core::num::NonZeroU32;
use core::ptr::NonNull;

use rust_alloc::vec::Vec;

use super::id::HeapId;
use super::root::Mutator;

/// A slot of the weak table. Slot `i` is stored as `i + 1`, so an object
/// header's `Cell<Option<WeakIndex>>` stays 4 bytes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct WeakIndex(NonZeroU32);

const _: () = assert!(size_of::<Cell<Option<WeakIndex>>>() == 4);

impl WeakIndex {
    fn of_slot(slot: usize) -> Self {
        u32::try_from(slot + 1)
            .ok()
            .and_then(NonZeroU32::new)
            .map(Self)
            .expect("weak table full")
    }

    fn slot(self) -> usize {
        self.0.get() as usize - 1
    }
}

/// A weak-table slot as of one generation: names one object, and stops
/// resolving once that object is collected, even if the slot is reused.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct WeakKey {
    index: WeakIndex,
    generation: u32,
}

impl WeakKey {
    pub(crate) fn index(self) -> WeakIndex {
        self.index
    }
}

/// A [`WeakKey`] and the context whose weak table it belongs to.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct ContextKey {
    pub(crate) key: WeakKey,
    pub(crate) heap: HeapId,
}

impl ContextKey {
    /// The referent's current address, or `None` once it was collected.
    ///
    /// # Panics
    /// If `mc` belongs to another context; the message names `handle`.
    #[inline]
    pub(crate) fn get_in<'gc, M: Mutator<'gc>>(self, mc: &M, handle: &str) -> Option<NonNull<u8>> {
        assert_eq!(
            self.heap,
            mc.window_heap_id(),
            "{handle} used in a different GcContext"
        );
        mc.weak_entry(self.key)
    }

    /// The referent in `weaks`, the weak table of context `heap`; `None`
    /// once collected, or if the key is another context's.
    #[inline]
    pub(crate) fn resolve(self, weaks: &WeakTable, heap: HeapId) -> Option<NonNull<u8>> {
        if self.heap != heap {
            return None;
        }
        weaks.get(self.key)
    }
}

/// One weak-table slot.
///
/// `generation` makes slot reuse detectable: it is bumped every time the slot
/// is cleared, so a `Weak` created against an older generation reports dead
/// instead of silently resolving to whichever object later took the slot.
/// A slot whose generation would wrap is never reused: a key from 2^32
/// generations ago would match again.
#[derive(Clone, Copy)]
struct WeakSlot {
    ptr: Option<NonNull<u8>>,
    generation: u32,
}

/// Indirection for weak references. Entries are cleared on sweep and reused.
#[derive(Default)]
pub(crate) struct WeakTable {
    entries: Vec<WeakSlot>,
    vacant: Vec<WeakIndex>,
}

impl WeakTable {
    /// The object's key, claiming a slot if it has none yet. `slot` is the
    /// object header's record of its entry.
    pub(crate) fn entry_for(
        &mut self,
        slot: &Cell<Option<WeakIndex>>,
        ptr: NonNull<u8>,
    ) -> WeakKey {
        if let Some(index) = slot.get() {
            return self.key_of(index);
        }
        let key = self.claim(Some(ptr));
        slot.set(Some(key.index()));
        key
    }

    fn claim(&mut self, ptr: Option<NonNull<u8>>) -> WeakKey {
        let index = match self.vacant.pop() {
            Some(index) => index,
            None => {
                self.entries.push(WeakSlot {
                    ptr: None,
                    generation: 0,
                });
                WeakIndex::of_slot(self.entries.len() - 1)
            }
        };
        let slot = &mut self.entries[index.slot()];
        slot.ptr = ptr;
        WeakKey {
            index,
            generation: slot.generation,
        }
    }

    fn key_of(&self, index: WeakIndex) -> WeakKey {
        WeakKey {
            index,
            generation: self.entries[index.slot()].generation,
        }
    }

    pub(crate) fn get(&self, key: WeakKey) -> Option<NonNull<u8>> {
        let slot = self.entries.get(key.index.slot())?;
        if slot.generation != key.generation {
            return None;
        }
        slot.ptr
    }

    pub(crate) fn clear(&mut self, index: WeakIndex) {
        if let Some(slot) = self.entries.get_mut(index.slot())
            && slot.ptr.take().is_some()
        {
            self.vacate(index);
        }
    }

    /// Retires a slot reserved for an object that was never built.
    fn release(&mut self, index: WeakIndex) {
        self.vacate(index);
    }

    /// Retires the current generation of an emptied slot, so existing keys
    /// stop resolving, and offers the slot for reuse unless the next
    /// generation would wrap.
    fn vacate(&mut self, index: WeakIndex) {
        let slot = &mut self.entries[index.slot()];
        if let Some(next) = slot.generation.checked_add(1) {
            slot.generation = next;
            self.vacant.push(index);
        }
    }

    /// Sets slot `index`'s generation, to reach the wrap without 2^32
    /// reuses.
    #[cfg(test)]
    fn set_generation(&mut self, index: WeakIndex, generation: u32) {
        self.entries[index.slot()].generation = generation;
    }

    #[cfg(test)]
    pub(crate) fn live_entries(&self) -> usize {
        self.entries.len() - self.vacant.len()
    }

    /// Retargets every entry whose object moved. Generations are kept: the
    /// object is the same, only its address changed.
    pub(crate) fn relocate(&mut self, forward: impl Fn(NonNull<u8>) -> Option<NonNull<u8>>) {
        for ptr in self.entries.iter_mut().filter_map(|slot| slot.ptr.as_mut()) {
            if let Some(new) = forward(*ptr) {
                *ptr = new;
            }
        }
    }
}

/// A slot reserved by `new_cyclic` while its value is built: its key
/// reports dead until [`fill`](Self::fill), so a `Weak` handed to the
/// initialiser cannot upgrade to the uninitialised object. Dropped unfilled,
/// when the initialiser panics, it gives the slot back.
pub(crate) struct Reserved<'t> {
    table: &'t RefCell<WeakTable>,
    key: WeakKey,
}

impl<'t> Reserved<'t> {
    pub(crate) fn new(table: &'t RefCell<WeakTable>) -> Self {
        let key = table.borrow_mut().claim(None);
        Self { table, key }
    }

    pub(crate) fn key(&self) -> WeakKey {
        self.key
    }

    /// Points the slot at the finished object, whose header records it in
    /// `slot`.
    pub(crate) fn fill(self, slot: &Cell<Option<WeakIndex>>, ptr: NonNull<u8>) -> WeakKey {
        let key = self.key;
        self.table.borrow_mut().entries[key.index.slot()].ptr = Some(ptr);
        slot.set(Some(key.index()));
        core::mem::forget(self);
        key
    }
}

impl Drop for Reserved<'_> {
    fn drop(&mut self) {
        self.table.borrow_mut().release(self.key.index);
    }
}

/// Which weak entries a collector's `destroy` clears.
#[derive(Clone, Copy)]
pub(crate) enum ClearWeak {
    /// None: the context is being torn down.
    No,
    /// Each destroyed object's own entry.
    Own,
}

#[cfg(test)]
mod tests {
    use core::cell::Cell;
    use core::ptr::NonNull;

    use super::WeakTable;

    /// The table never dereferences its pointers, so any address will do.
    fn object(addr: usize) -> NonNull<u8> {
        NonNull::new(core::ptr::without_provenance_mut(addr)).unwrap()
    }

    #[test]
    fn a_slot_whose_generation_would_wrap_is_retired() {
        let mut table = WeakTable::default();
        let stale = table.entry_for(&Cell::new(None), object(8));
        table.clear(stale.index());
        table.set_generation(stale.index(), u32::MAX);
        let last = table.entry_for(&Cell::new(None), object(16));
        assert_eq!(last.index(), stale.index(), "the slot is reused until then");
        table.clear(last.index());

        let fresh = table.entry_for(&Cell::new(None), object(24));
        assert_ne!(fresh.index(), stale.index(), "the slot is never reused");
        assert_eq!(table.get(fresh), Some(object(24)));
    }
}
