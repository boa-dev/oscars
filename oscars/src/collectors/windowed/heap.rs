//! The heap `windowed` allocates from. One of two backends:
//!
//! - `mempool3`'s size-class slabs, the default;
//! - the non-moving Immix block allocator (`alloc::immix`), with the
//!   `immix` feature.
//!
//! Both offer the same operations under the same names, so the collector is
//! written once against [`Heap`]. Allocations go through [`alloc_layout`],
//! evacuation through [`evacuate`].
//!
//! Allocation is split into an inlined fast path, which for a layout known at
//! compile time folds down to a few loads, a compare and a store, and an
//! out-of-line `#[cold]` slow path for new pages, large objects
//! and allocator errors.

use core::alloc::Layout;
use core::ptr::NonNull;

use crate::collectors::alloc_error::AllocError;

#[cfg(not(feature = "immix"))]
mod backend {
    use core::alloc::Layout;
    use core::num::NonZeroUsize;
    use core::ptr::NonNull;

    use rust_alloc::alloc::{alloc, dealloc, handle_alloc_error};
    use rust_alloc::vec::Vec;

    pub(crate) use crate::alloc::mempool3::Evacuation;
    pub use crate::alloc::mempool3::PoolAllocError as HeapError;
    use crate::alloc::mempool3::PoolAllocator;

    /// Requests up to this many bytes take the cached fast path. Larger ones
    /// go straight to `mempool3`.
    const CACHED_MAX_SIZE: usize = 512;

    /// Key size step: mempool3 size classes are multiples of 8.
    const KEY_GRANULE: usize = 8;

    /// Requests aligned to at most this take the cached fast path.
    const CACHED_MAX_ALIGN: usize = 16;

    /// One key per 8-byte size step, times two alignment buckets (up to 8,
    /// and 16).
    const KEYS: usize = CACHED_MAX_SIZE / KEY_GRANULE * 2;

    /// The cache key of `layout`: its size rounded up to [`KEY_GRANULE`]
    /// and its alignment bucket. `None` for a layout that takes the
    /// uncached path. A constant for a layout known at compile time.
    ///
    /// Every size within a key maps to the same `mempool3` size class: size
    /// classes are multiples of 8, so the smallest class that holds the
    /// key's largest size holds each of its smaller sizes too, and none
    /// smaller does.
    #[inline(always)]
    const fn cache_key(layout: Layout) -> Option<usize> {
        let size = layout.size();
        if size > CACHED_MAX_SIZE || layout.align() > CACHED_MAX_ALIGN {
            return None;
        }
        let step = if size == 0 {
            0
        } else {
            (size - 1) / KEY_GRANULE
        };
        Some(step * 2 + (layout.align() > KEY_GRANULE) as usize)
    }

    /// The largest layout of `key`'s size step and alignment bucket.
    const fn key_layout(key: usize) -> Layout {
        let size = (key / 2 + 1) * KEY_GRANULE;
        let align = if key.is_multiple_of(2) {
            KEY_GRANULE
        } else {
            CACHED_MAX_ALIGN
        };
        match Layout::from_size_align(size, align) {
            Ok(layout) => layout,
            Err(_) => panic!("key layouts are valid"),
        }
    }

    /// Where one cache key allocates from.
    #[derive(Clone, Copy)]
    struct Cursor {
        /// Index in `slot_pools` of the page the fast path claims slots
        /// from.
        page: Option<usize>,
        /// The pages below this index of the key's size class are not yet
        /// searched for a free slot since the last sweep; `None` means
        /// none has been. Searched downward, newest first, as `mempool3`
        /// does, so every page is visited once per cycle rather than once
        /// per refill.
        scan: Option<usize>,
        /// The key's slot size, learnt from the first slot `mempool3`
        /// hands out for it.
        slot_size: Option<NonZeroUsize>,
    }

    impl Cursor {
        const EMPTY: Self = Self {
            page: None,
            scan: None,
            slot_size: None,
        };
    }

    /// `mempool3`'s slabs, with a per-size cached page in front, plus a
    /// large-object space for allocations bigger than its largest size
    /// class.
    ///
    /// A large object has an allocation of its own and never moves:
    /// compaction only plans slab pools, so it never offers one as a
    /// source.
    pub(crate) struct Heap {
        pool: PoolAllocator<'static>,
        /// Per cache key, the page allocations come from.
        cursors: [Cursor; KEYS],
        /// Sorted by address.
        large: Vec<Large>,
    }

    impl Default for Heap {
        fn default() -> Self {
            Self {
                pool: PoolAllocator::default(),
                cursors: [Cursor::EMPTY; KEYS],
                large: Vec::new(),
            }
        }
    }

    struct Large {
        ptr: NonNull<u8>,
        layout: Layout,
    }

    impl Heap {
        #[must_use]
        pub(crate) fn with_page_size(mut self, page_size: usize) -> Self {
            self.pool = core::mem::take(&mut self.pool).with_page_size(page_size);
            self
        }

        /// Uninitialised space for `layout`, and the bytes it occupies: a
        /// slab slot (its size class) if a class fits, else a large object
        /// (its own size).
        #[inline(always)]
        pub(crate) fn alloc_layout(
            &mut self,
            layout: Layout,
        ) -> Result<(NonNull<u8>, usize), HeapError> {
            if let Some(key) = cache_key(layout)
                && let Some(page) = self.cursors[key].page
                && let Some(page) = self.pool.slot_pools.get(page)
                && let Some(slot) = page.alloc_slot()
            {
                return Ok((slot, page.slot_size));
            }
            self.claim_slow(layout)
        }

        /// [`alloc_layout`](Self::alloc_layout) once the cached page is
        /// full, or for a layout with no cache key.
        #[cold]
        #[inline(never)]
        fn claim_slow(&mut self, layout: Layout) -> Result<(NonNull<u8>, usize), HeapError> {
            let Some(key) = cache_key(layout) else {
                return match self.pool.try_alloc_layout(layout) {
                    Ok(slot) => Ok((slot, self.pool.slot_pools[self.page_index(slot)].slot_size)),
                    Err(HeapError::ObjectTooLarge { .. }) => {
                        Ok((self.alloc_large(layout), layout.size()))
                    }
                    Err(e) => Err(e),
                };
            };
            let cursor = self.cursors[key];
            // The fast path does not check alignment, so the page must suit
            // every layout of the key's bucket.
            let align = key_layout(key).align();
            let searched = cursor.slot_size.is_some();
            if let Some(slot_size) = cursor.slot_size {
                // Continue the search down the existing pages of the class.
                let pages = &self.pool.slot_pools;
                let mut i = cursor
                    .scan
                    .map_or(pages.len(), |scan| scan.min(pages.len()));
                while i > 0 {
                    i -= 1;
                    let page = &pages[i];
                    if page.slot_size == slot_size.get()
                        && page.align >= align
                        && let Some(slot) = page.alloc_slot()
                    {
                        self.cursors[key] = Cursor {
                            page: Some(i),
                            scan: Some(i),
                            ..cursor
                        };
                        return Ok((slot, slot_size.get()));
                    }
                }
            }
            // Every page of the class is full, or the class is not known
            // yet. `mempool3` hands out a slot from a recycled or new page,
            // or, for an unknown class, from any page with room. Asking with
            // the key's largest layout lands in the key's class and
            // alignment bucket.
            //
            // This duplicates part of `PoolAllocator::alloc_slot_slow`'s
            // work: it searches every pool again before taking a new one.
            // The wrapper cannot take a page itself, because `SlotPool`
            // cannot be named outside `mempool3`.
            let slot = self.pool.try_alloc_layout(key_layout(key))?;
            let page = self.page_index(slot);
            let slot_size = self.pool.slot_pools[page].slot_size;
            self.cursors[key] = Cursor {
                page: Some(page),
                // After a full search nothing below has room until the next
                // sweep. Otherwise `mempool3` stopped at the first page with
                // room, newest first, so the search goes on below it.
                scan: Some(if searched { 0 } else { page }),
                slot_size: NonZeroUsize::new(slot_size),
            };
            Ok((slot, slot_size))
        }

        /// The index in `slot_pools` of the page holding `slot`.
        fn page_index(&self, slot: NonNull<u8>) -> usize {
            self.page_at(slot.addr().get())
                .expect("a slot mempool3 handed out is in a page")
        }

        /// The index in `slot_pools` of the page whose slots span `addr`.
        fn page_at(&self, addr: usize) -> Option<usize> {
            let ranges = &self.pool.sorted_ranges;
            let at = ranges.partition_point(|&(base, _, _)| base <= addr);
            let &(_, end, index) = ranges.get(at.checked_sub(1)?)?;
            (addr < end).then_some(index)
        }

        fn alloc_large(&mut self, layout: Layout) -> NonNull<u8> {
            // A cell always has a header, so the size is never zero.
            debug_assert!(layout.size() > 0);
            // SAFETY: `layout` has a non-zero size.
            let Some(ptr) = NonNull::new(unsafe { alloc(layout) }) else {
                handle_alloc_error(layout)
            };
            let at = self.large.partition_point(|l| l.ptr < ptr);
            self.large.insert(at, Large { ptr, layout });
            ptr
        }

        fn large_index(&self, addr: usize) -> Option<usize> {
            self.large
                .binary_search_by_key(&addr, |l| l.ptr.addr().get())
                .ok()
        }

        /// Frees the slot or large object at `ptr` without running its
        /// destructor. Returns `false` if nothing is allocated there.
        pub(crate) fn free_slot(&mut self, ptr: NonNull<u8>) -> bool {
            if let Some(index) = self.large_index(ptr.addr().get()) {
                let large = self.large.remove(index);
                // SAFETY: allocated in `alloc_large` with this layout.
                unsafe { dealloc(large.ptr.as_ptr(), large.layout) };
                return true;
            }
            self.pool.free_slot(ptr)
        }

        /// Every live slot, then every large object.
        pub(crate) fn iter_live_slots(&self) -> impl Iterator<Item = NonNull<u8>> + '_ {
            self.pool
                .iter_live_slots()
                .chain(self.large.iter().map(|l| l.ptr))
        }

        /// Bytes of every live slot (its size class) and large object (its
        /// own size): the sum of what [`alloc_layout`](Self::alloc_layout)
        /// charged for them.
        pub(crate) fn live_bytes(&self) -> usize {
            let slots: usize = self
                .pool
                .slot_pools
                .iter()
                .map(|pool| pool.slot_size * pool.live.get())
                .sum();
            slots + self.large.iter().map(|l| l.layout.size()).sum::<usize>()
        }

        /// The live slot or large object starting exactly at `addr`, as a
        /// pointer derived from its allocation.
        #[must_use]
        pub(crate) fn live_slot_at(&self, addr: usize) -> Option<NonNull<u8>> {
            match self.page_at(addr) {
                Some(page) => self.pool.slot_pools[page].live_slot_at(addr),
                None => self.large_index(addr).map(|i| self.large[i].ptr),
            }
        }

        /// Slab pools plus large objects.
        #[cfg(test)]
        #[must_use]
        pub(crate) fn pools_len(&self) -> usize {
            self.pool.pools_len() + self.large.len()
        }

        /// Releases empty pools. Pool indices change, and the sweep freed
        /// slots in pages already searched, so every cursor starts over;
        /// each key keeps its slot size, which never changes.
        pub(crate) fn drop_empty_pools(&mut self) {
            self.pool.drop_empty_pools();
            for cursor in &mut self.cursors {
                cursor.page = None;
                cursor.scan = None;
            }
        }

        #[must_use]
        pub(crate) fn plan_evacuation(
            &self,
            max_live_percent: usize,
            movable: impl Fn(NonNull<u8>) -> bool,
        ) -> Option<Evacuation> {
            self.pool.plan_evacuation(max_live_percent, movable)
        }

        pub(crate) fn evacuation_sources<'a>(
            &'a self,
            evacuation: &'a Evacuation,
        ) -> impl Iterator<Item = NonNull<u8>> + 'a {
            self.pool.evacuation_sources(evacuation)
        }

        /// The slot's pool knows its alignment, so `_align` is unused.
        pub(crate) fn evacuate(
            &mut self,
            evacuation: &mut Evacuation,
            ptr: NonNull<u8>,
            _align: usize,
        ) -> Result<NonNull<u8>, HeapError> {
            self.pool.evacuate(evacuation, ptr)
        }

        pub(crate) fn finish_evacuation(&mut self, evacuation: &Evacuation) {
            self.pool.finish_evacuation(evacuation);
        }

        /// Slab pools, then one single-slot "pool" per large object.
        #[cfg(feature = "heap-stats")]
        pub(crate) fn pool_occupancy(
            &self,
        ) -> impl Iterator<Item = crate::alloc::mempool3::PoolOccupancy> + '_ {
            self.pool.pool_occupancy().chain(self.large.iter().map(|l| {
                crate::alloc::mempool3::PoolOccupancy {
                    slot_size: l.layout.size(),
                    slot_count: 1,
                    live: 1,
                    bytes: l.layout.size(),
                }
            }))
        }

        /// The owning pool's index and slot size; a large object counts as
        /// a pool of its own, numbered after the slab pools.
        #[cfg(feature = "heap-stats")]
        pub(crate) fn locate(&self, ptr: NonNull<u8>) -> Option<(usize, usize)> {
            self.pool.locate(ptr).or_else(|| {
                let index = self.large_index(ptr.addr().get())?;
                Some((
                    self.pool.pools_len() + index,
                    self.large[index].layout.size(),
                ))
            })
        }
    }

    impl Drop for Heap {
        fn drop(&mut self) {
            for large in &self.large {
                // SAFETY: allocated in `alloc_large` with this layout.
                unsafe { dealloc(large.ptr.as_ptr(), large.layout) };
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use core::alloc::Layout;
        use core::ptr::NonNull;

        use rust_alloc::vec::Vec;

        use super::Heap;
        use super::{KEYS, cache_key, key_layout};

        const SLOT: Layout = match Layout::from_size_align(112, 8) {
            Ok(layout) => layout,
            Err(_) => panic!(),
        };

        /// The slot `heap` claims for `layout`, without its size.
        fn claim(heap: &mut Heap, layout: Layout) -> NonNull<u8> {
            heap.alloc_layout(layout).unwrap().0
        }

        /// Sizes within one 8-byte step share a key, alignments up to 8 and
        /// 16 do not, and each key's largest layout maps back to it.
        #[test]
        fn keys_cover_size_steps_and_alignment_buckets() {
            let key = |size, align| cache_key(Layout::from_size_align(size, align).unwrap());
            assert_eq!(key(0, 1), Some(0));
            assert_eq!(key(1, 1), Some(0));
            assert_eq!(key(8, 8), Some(0));
            assert_eq!(key(8, 16), Some(1));
            assert_eq!(key(9, 4), Some(2));
            assert_eq!(key(512, 8), Some(KEYS - 2));
            assert_eq!(key(512, 16), Some(KEYS - 1));
            assert_eq!(key(513, 8), None);
            assert_eq!(key(64, 32), None);
            for k in 0..KEYS {
                assert_eq!(cache_key(key_layout(k)), Some(k));
            }
        }

        /// After a sweep, slots freed in existing pages are handed out again
        /// before any new page is taken.
        #[test]
        fn freed_slots_are_reused_before_new_pages() {
            let mut heap = Heap::default().with_page_size(4096);
            let first = claim(&mut heap, SLOT);
            let per_page = heap.pool.slot_pools[heap.page_index(first)].slot_count;
            // Whole pages, so every free slot afterwards is a freed one.
            let count = per_page * if cfg!(miri) { 3 } else { 20 };
            let slots: Vec<NonNull<u8>> = core::iter::once(first)
                .chain((1..count).map(|_| claim(&mut heap, SLOT)))
                .collect();
            let mut freed = Vec::new();
            for (i, &slot) in slots.iter().enumerate() {
                if i % 2 == 0 {
                    assert!(heap.free_slot(slot));
                    freed.push(slot);
                }
            }
            heap.drop_empty_pools();
            let pools = heap.pools_len();
            for _ in 0..freed.len() {
                let slot = claim(&mut heap, SLOT);
                assert!(freed.contains(&slot), "a freed slot is reused");
            }
            assert_eq!(heap.pools_len(), pools, "no new page while slots were free");
        }

        /// The two alignment buckets of one size never share a page that
        /// only suits the smaller alignment.
        #[test]
        fn alignment_buckets_keep_their_alignment() {
            let mut heap = Heap::default().with_page_size(4096);
            let loose = Layout::from_size_align(48, 8).unwrap();
            let tight = Layout::from_size_align(48, 16).unwrap();
            for _ in 0..if cfg!(miri) { 50 } else { 500 } {
                claim(&mut heap, loose);
                let slot = claim(&mut heap, tight);
                assert_eq!(slot.addr().get() % 16, 0);
            }
        }

        /// A layout no size class fits becomes a large object.
        #[test]
        fn oversized_layouts_go_large() {
            let mut heap = Heap::default();
            let big = Layout::from_size_align(70_000, 8).unwrap();
            let large = claim(&mut heap, big);
            assert_eq!(heap.live_slot_at(large.addr().get()), Some(large));
            assert!(heap.free_slot(large));
        }

        /// Each allocation is charged its slot's size class, or a large
        /// object's own size, on the cached, uncached and large paths, and
        /// `live_bytes` is what the live ones were charged.
        #[test]
        fn allocations_are_charged_their_slot_size() {
            let mut heap = Heap::default();
            let small = Layout::from_size_align(100, 8).unwrap();
            let medium = Layout::from_size_align(600, 8).unwrap();
            let big = Layout::from_size_align(70_000, 8).unwrap();
            assert!(cache_key(small).is_some() && cache_key(medium).is_none());
            let (first, first_bytes) = heap.alloc_layout(small).unwrap();
            let (_, cached_bytes) = heap.alloc_layout(small).unwrap();
            let (uncached, uncached_bytes) = heap.alloc_layout(medium).unwrap();
            let (large, large_bytes) = heap.alloc_layout(big).unwrap();
            assert_eq!(
                (first_bytes, cached_bytes, uncached_bytes, large_bytes),
                (112, 112, 1024, 70_000)
            );
            assert_eq!(heap.live_bytes(), 2 * 112 + 1024 + 70_000);
            for ptr in [first, uncached, large] {
                assert!(heap.free_slot(ptr));
            }
            assert_eq!(heap.live_bytes(), 112);
        }
    }
}
#[cfg(feature = "immix")]
mod backend {
    use core::alloc::Layout;
    use core::ptr::NonNull;

    pub(crate) use crate::alloc::immix::Evacuation;
    pub use crate::alloc::immix::ImmixAllocError as HeapError;

    pub(crate) type Heap = crate::alloc::immix::ImmixHeap;

    /// Every object's size is rounded up to this. Private in `immix`.
    const GRANULE: usize = 8;

    /// Immix already gives oversized layouts an allocation of their own.
    /// Charges the size rounded up to the granule.
    #[inline]
    pub(crate) fn alloc_layout(
        heap: &mut Heap,
        layout: Layout,
    ) -> Result<(NonNull<u8>, usize), HeapError> {
        let ptr = heap.alloc_layout(layout)?;
        let size = if layout.size() == 0 { 1 } else { layout.size() };
        Ok((ptr, size.next_multiple_of(GRANULE)))
    }

    /// Immix keeps no count of live bytes, so this is the bytes it holds
    /// from the global allocator: blocks with a line in use, the empty
    /// blocks it keeps for reuse, and large objects. An over-estimate, so
    /// pacing on this backend lets the heap grow further than it should.
    pub(crate) fn live_bytes(heap: &Heap) -> usize {
        heap.heap_size()
    }

    /// Immix never moves, so no evacuation exists to call this with.
    pub(crate) fn evacuate(
        heap: &mut Heap,
        evacuation: &mut Evacuation,
        ptr: NonNull<u8>,
        _align: usize,
    ) -> Result<NonNull<u8>, HeapError> {
        heap.evacuate(evacuation, ptr)
    }
}

pub(crate) use backend::HeapError;
pub(crate) use backend::{Evacuation, Heap};

#[cfg(test)]
std::thread_local! {
    static FAIL_NEXT_ALLOC: core::cell::Cell<bool> = const { core::cell::Cell::new(false) };
}

/// Makes this thread's next allocation fail, to reach the error path of a
/// heap that otherwise only fails by aborting.
#[cfg(test)]
pub(crate) fn fail_next_alloc() {
    FAIL_NEXT_ALLOC.with(|fail| fail.set(true));
}

/// The failure [`fail_next_alloc`] asked for, if any.
#[cfg(test)]
fn forced_failure() -> Result<(), AllocError> {
    if FAIL_NEXT_ALLOC.with(|fail| fail.replace(false)) {
        return Err(AllocError::OutOfMemory);
    }
    Ok(())
}

/// Claims uninitialised space for `layout`, and returns the bytes it
/// occupies (header included, rounded up to the slot or granule). Never
/// fails for being too large: a layout no size class fits gets an
/// allocation of its own.
#[inline(always)]
pub(crate) fn alloc_layout(
    heap: &mut Heap,
    layout: Layout,
) -> Result<(NonNull<u8>, usize), AllocError> {
    #[cfg(test)]
    forced_failure()?;
    #[cfg(not(feature = "immix"))]
    let claimed = heap.alloc_layout(layout);
    #[cfg(feature = "immix")]
    let claimed = backend::alloc_layout(heap, layout);
    claimed.map_err(|err| alloc_error(err, layout))
}

/// The shared error for `err`, from allocating `layout`.
#[cold]
fn alloc_error(err: HeapError, layout: Layout) -> AllocError {
    #[cfg(not(feature = "immix"))]
    return match err {
        HeapError::OutOfMemory | HeapError::AllocIdExhausted => AllocError::OutOfMemory,
        HeapError::ObjectTooLarge { size, align } => AllocError::TooLarge { size, align },
        HeapError::LayoutError(_) | HeapError::AlignmentNotPossible => {
            AllocError::too_large(layout)
        }
    };
    #[cfg(feature = "immix")]
    return match err {
        HeapError::OutOfMemory => AllocError::OutOfMemory,
        HeapError::LayoutError(_) => AllocError::too_large(layout),
    };
}

/// Bytes of the live objects, counted as [`alloc_layout`] charged them.
pub(crate) fn live_bytes(heap: &Heap) -> usize {
    #[cfg(not(feature = "immix"))]
    return heap.live_bytes();
    #[cfg(feature = "immix")]
    return backend::live_bytes(heap);
}

/// Copies the evacuation source at `ptr`, an object aligned to `align`, and
/// records the move.
pub(crate) fn evacuate(
    heap: &mut Heap,
    evacuation: &mut Evacuation,
    ptr: NonNull<u8>,
    align: usize,
) -> Result<NonNull<u8>, HeapError> {
    #[cfg(not(feature = "immix"))]
    return heap.evacuate(evacuation, ptr, align);
    #[cfg(feature = "immix")]
    return backend::evacuate(heap, evacuation, ptr, align);
}
