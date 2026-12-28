//! size-class memory pool. typed GC objects go into per size class slot pools
//! where freed slots are reused lowest address first, raw byte allocations
//! use separate bump pages

use core::{cell::Cell, ptr::NonNull};
use rust_alloc::alloc::{Layout, LayoutError};
use rust_alloc::vec::Vec;

mod alloc;
mod evacuate;

use alloc::{BumpPage, SlotPool};
pub use alloc::{ErasedPoolPointer, PoolItem, PoolPointer};
pub use evacuate::Evacuation;

#[cfg(test)]
mod tests;

#[derive(Debug, Clone)]
pub enum PoolAllocError {
    LayoutError(LayoutError),
    OutOfMemory,
    AlignmentNotPossible,
    AllocIdExhausted,
    /// No size class can hold a value of this size and alignment.
    ObjectTooLarge {
        size: usize,
        align: usize,
    },
}

impl From<LayoutError> for PoolAllocError {
    fn from(value: LayoutError) -> Self {
        Self::LayoutError(value)
    }
}

/// Slot sizes. 112 sits between 96 and 128 because a 24-byte GC header plus
/// an engine's ordinary object (88 bytes in Boa) lands exactly there; without
/// it every such object pays 16 bytes of rounding.
const SIZE_CLASSES: &[usize] = &[
    16, 24, 32, 48, 64, 96, 112, 128, 192, 256, 512, 1024, 2048, 4096, 8192, 16384, 32768, 65536,
];

/// Smallest size class that fits `size` **and** divides evenly by `align`,
/// so consecutive slots stay aligned.
///
/// Returns the class index; `alloc_cache` is keyed by it. `None` when the
/// request exceeds the largest class — an error rather than a panic from
/// inside a GC allocator (allocator_review.md X-3).
#[inline]
fn size_class_index_for(size: usize, align: usize) -> Option<usize> {
    debug_assert!(align.is_power_of_two());
    let start = SIZE_CLASSES.partition_point(|&sc| sc < size);
    SIZE_CLASSES
        .iter()
        .enumerate()
        .skip(start)
        .find(|&(_, &sc)| sc % align == 0)
        .map(|(i, _)| i)
}

const DEFAULT_PAGE_SIZE: usize = 262_144;
const DEFAULT_HEAP_THRESHOLD: usize = 2_097_152;

/// One slot pool's occupancy; see [`PoolAllocator::pool_occupancy`].
#[cfg(feature = "heap-stats")]
#[derive(Debug, Clone, Copy)]
pub struct PoolOccupancy {
    pub slot_size: usize,
    pub slot_count: usize,
    pub live: usize,
    /// Bytes the pool holds from the global allocator, bitmap included.
    pub bytes: usize,
}

#[derive(Debug)]
pub struct PoolAllocator<'alloc> {
    pub(crate) heap_threshold: usize,
    pub(crate) page_size: usize,
    pub(crate) current_heap_size: usize,
    // per size-class slot pools
    pub(crate) slot_pools: Vec<SlotPool>,
    // bump pages for raw byte allocs
    pub(crate) bump_pages: Vec<BumpPage>,
    // cached index of the last pool used by free_slot
    pub(crate) free_cache: Cell<usize>,
    // per size class cached index of the last pool used by alloc_slot
    pub(crate) alloc_cache: [Cell<usize>; SIZE_CLASSES.len()],
    // empty slot pools kept alive to avoid OS reallocation on the next cycle
    pub(crate) recycled_pools: Vec<SlotPool>,
    // maximum number of idle pages held across all size classes
    pub(crate) max_recycled: usize,
    // sorted (slot_base, slot_end, pool_idx) index for O(log n) lookups
    pub(crate) sorted_ranges: Vec<(usize, usize, usize)>,

    _marker: core::marker::PhantomData<&'alloc ()>,
}

impl<'alloc> Default for PoolAllocator<'alloc> {
    fn default() -> Self {
        Self {
            heap_threshold: DEFAULT_HEAP_THRESHOLD,
            page_size: DEFAULT_PAGE_SIZE,
            current_heap_size: 0,
            slot_pools: Vec::new(),
            bump_pages: Vec::new(),
            free_cache: Cell::new(usize::MAX),
            alloc_cache: core::array::from_fn(|_| Cell::new(usize::MAX)),
            recycled_pools: Vec::new(),
            // keep two empty pages per size class to reduce OS overhead
            max_recycled: SIZE_CLASSES.len() * 2,
            sorted_ranges: Vec::new(),

            _marker: core::marker::PhantomData,
        }
    }
}

impl<'alloc> PoolAllocator<'alloc> {
    pub fn with_page_size(mut self, page_size: usize) -> Self {
        self.page_size = page_size;
        self
    }
    pub fn with_heap_threshold(mut self, heap_threshold: usize) -> Self {
        self.heap_threshold = heap_threshold;
        self
    }

    /// total live slot pool + bump page count
    pub fn pools_len(&self) -> usize {
        self.slot_pools.len() + self.bump_pages.len()
    }

    /// exact heap size in bytes
    fn heap_size(&self) -> usize {
        self.current_heap_size
    }

    /// Iterates over every live slot pointer across all slot pools.
    ///
    /// Yields one `NonNull<u8>` per allocated (not yet freed) slot.
    pub fn iter_live_slots(&self) -> impl Iterator<Item = core::ptr::NonNull<u8>> + '_ {
        self.slot_pools.iter().flat_map(|pool| pool.iter_live())
    }

    /// Whether `addr` is the start of a live slot in any pool.
    #[must_use]
    pub fn is_live_slot_start(&self, addr: usize) -> bool {
        self.slot_pools.iter().any(|p| p.is_live_slot_start(addr))
    }

    /// The live slot starting exactly at `addr`, as a pointer derived from
    /// its pool's buffer, so it can be dereferenced even when `addr` came
    /// from an integer (a conservatively scanned word).
    #[must_use]
    pub fn live_slot_at(&self, addr: usize) -> Option<NonNull<u8>> {
        self.slot_pools.iter().find_map(|p| p.live_slot_at(addr))
    }

    /// Per-pool occupancy of every active slot pool, for fragmentation
    /// diagnostics.
    #[cfg(feature = "heap-stats")]
    pub fn pool_occupancy(&self) -> impl Iterator<Item = PoolOccupancy> + '_ {
        self.slot_pools.iter().map(|pool| PoolOccupancy {
            slot_size: pool.slot_size,
            slot_count: pool.slot_count,
            live: pool.live.get(),
            bytes: pool.layout.size(),
        })
    }

    /// The owning pool's index and slot size for a slot pointer.
    #[cfg(feature = "heap-stats")]
    pub(crate) fn locate(&self, ptr: NonNull<u8>) -> Option<(usize, usize)> {
        let idx = self.find_pool_idx(ptr)?;
        Some((idx, self.slot_pools[idx].slot_size))
    }

    pub fn is_below_threshold(&self) -> bool {
        // keep 25% headroom so collection fires before the last page fills
        let margin = self.heap_threshold / 4;
        self.heap_size() <= self.heap_threshold.saturating_sub(margin)
    }

    pub fn increase_threshold(&mut self) {
        self.heap_threshold += self.page_size * 4;
    }
}

impl<'alloc> PoolAllocator<'alloc> {
    /// rebuild `sorted_ranges` from current `slot_pools`
    ///
    /// needed because removing empty pools changes the indices
    fn rebuild_sorted_ranges(&mut self) {
        self.sorted_ranges.clear();
        for (i, pool) in self.slot_pools.iter().enumerate() {
            let (base, end) = pool.slot_range();
            self.sorted_ranges.push((base, end, i));
        }
        self.sorted_ranges
            .sort_unstable_by_key(|&(base, _, _)| base);
    }

    /// binary search `sorted_ranges` for the pool owning `ptr`
    ///
    /// returns the `slot_pools` index or `None` if it belongs to a bump page
    #[inline]
    fn find_pool_idx(&self, ptr: NonNull<u8>) -> Option<usize> {
        let addr = ptr.as_ptr() as usize;
        // partition_point finds the first entry where slot_base > addr,
        // so the candidate is at index - 1
        let idx = self
            .sorted_ranges
            .partition_point(|&(base, _, _)| base <= addr);
        if idx == 0 {
            return None;
        }
        let &(_, end, pool_idx) = &self.sorted_ranges[idx - 1];
        if addr < end { Some(pool_idx) } else { None }
    }

    #[inline]
    pub fn try_alloc<T>(&mut self, value: T) -> Result<PoolPointer<'alloc, T>, PoolAllocError> {
        let slot_ptr = self.try_alloc_layout(Layout::new::<PoolItem<T>>())?;
        // SAFETY: the slot is freshly claimed, and sized and aligned for
        // `PoolItem<T>`.
        unsafe {
            let dst = slot_ptr.as_ptr() as *mut PoolItem<T>;
            dst.write(PoolItem(value));
            Ok(PoolPointer::from_raw(NonNull::new_unchecked(dst)))
        }
    }

    /// Claims an uninitialised slot in the smallest size class that fits
    /// `layout`, for a value whose size is only known at run time.
    ///
    /// # Errors
    /// [`PoolAllocError::ObjectTooLarge`] when no size class fits, or an
    /// error from allocating a new pool.
    #[inline]
    pub fn try_alloc_layout(&mut self, layout: Layout) -> Result<NonNull<u8>, PoolAllocError> {
        let needed = layout.size().max(8);
        let align = layout.align();
        let sc_idx = size_class_index_for(needed, align).ok_or(PoolAllocError::ObjectTooLarge {
            size: needed,
            align,
        })?;
        let slot_size = SIZE_CLASSES[sc_idx];

        let cached_idx = self.alloc_cache[sc_idx].get();
        if cached_idx < self.slot_pools.len() {
            let pool = &self.slot_pools[cached_idx];
            if pool.slot_size == slot_size
                && pool.align >= align
                && let Some(slot_ptr) = pool.alloc_slot()
            {
                return Ok(slot_ptr);
            }
        }

        let (_, slot_ptr) = self.alloc_slot_slow(sc_idx, align, &[])?;
        Ok(slot_ptr)
    }

    /// Claims a slot of size class `sc_idx` aligned to `align`, from any
    /// pool not flagged in `avoid` (indexed by pool), else from a recycled
    /// or fresh pool. Returns the owning pool's index and the slot.
    fn alloc_slot_slow(
        &mut self,
        sc_idx: usize,
        align: usize,
        avoid: &[bool],
    ) -> Result<(usize, NonNull<u8>), PoolAllocError> {
        let slot_size = SIZE_CLASSES[sc_idx];

        // try existing pools with matching slot_size first
        for (i, pool) in self.slot_pools.iter().enumerate().rev() {
            if pool.slot_size == slot_size
                && pool.align >= align
                && !avoid.get(i).copied().unwrap_or(false)
                && let Some(slot_ptr) = pool.alloc_slot()
            {
                self.alloc_cache[sc_idx].set(i);
                return Ok((i, slot_ptr));
            }
        }

        // need a new pool for this size class
        // try the recycle list first
        // to avoid a round trip through the OS allocator
        let pool = if let Some(pos) = self
            .recycled_pools
            .iter()
            .rposition(|p| p.slot_size == slot_size && p.align >= align)
        {
            // pool.reset() was already called in drop_empty_pools when it was parked
            self.recycled_pools.swap_remove(pos)
        } else {
            // Recycle list had no match, allocate a fresh page from the OS.
            let total = self.page_size.max(slot_size * 4);
            let new_pool = SlotPool::try_init(slot_size, total, align)?;
            self.current_heap_size += new_pool.layout.size();
            new_pool
        };
        let slot_ptr = pool.alloc_slot().ok_or(PoolAllocError::OutOfMemory)?;
        let insert_idx = self.slot_pools.len();
        // insert new pool into sorted index
        let (base, end) = pool.slot_range();
        let spos = self.sorted_ranges.partition_point(|&(b, _, _)| b < base);
        self.sorted_ranges.insert(spos, (base, end, insert_idx));
        self.slot_pools.push(pool);
        self.alloc_cache[sc_idx].set(insert_idx);
        Ok((insert_idx, slot_ptr))
    }

    /// drops the value at `ptr` and returns the slot to the allocator
    ///
    /// # Safety
    /// `ptr` must be a live `PoolItem<T>` allocated by this allocator,
    /// must not be used after this call
    #[inline]
    pub unsafe fn free_slot_typed<T>(&mut self, ptr: NonNull<PoolItem<T>>) {
        // SAFETY: guaranteed by caller
        unsafe { core::ptr::drop_in_place(ptr.as_ptr()) };
        self.free_slot(ptr.cast::<u8>());
    }

    #[inline]
    /// Frees a slot, returning `false` if no pool owns it or it was already
    /// vacant (a double free).
    pub fn free_slot(&mut self, ptr: NonNull<u8>) -> bool {
        // Fast path: check if the pointer belongs to the last used pool
        let cached = self.free_cache.get();
        if cached < self.slot_pools.len() && self.slot_pools[cached].owns(ptr) {
            return self.slot_pools[cached].free_slot(ptr);
        }

        // O(log n) binary search via the sorted address range index
        if let Some(pool_idx) = self.find_pool_idx(ptr) {
            self.free_cache.set(pool_idx);
            return self.slot_pools[pool_idx].free_slot(ptr);
        }
        debug_assert!(
            false,
            "free_slot called with pointer {ptr:p} not owned by any slot pool"
        );
        false
    }

    /// bump allocate raw bytes onto a BumpPage
    pub fn try_alloc_bytes(&mut self, layout: Layout) -> Result<NonNull<[u8]>, PoolAllocError> {
        // try the most recent bump page first
        if let Some(page) = self.bump_pages.last()
            && let Ok(ptr) = page.try_alloc(layout)
        {
            return Ok(ptr);
        }
        // allocate a new bump page with margin for padding
        let margin = 64;
        let total = self.page_size.max(layout.size() + layout.align() + margin);
        let max_align = layout.align().max(16);
        let page = BumpPage::try_init(total, max_align)?;
        self.current_heap_size += page.layout.size();
        let ptr = page
            .try_alloc(layout)
            .map_err(|_| PoolAllocError::OutOfMemory)?;
        self.bump_pages.push(page);
        Ok(ptr)
    }

    /// decrement live allocation count for the page owning ptr
    pub fn dealloc_bytes(&mut self, ptr: NonNull<u8>) {
        for page in self.bump_pages.iter().rev() {
            if page.owns(ptr) {
                page.dealloc();
                return;
            }
        }
    }

    /// try to shrink a raw allocation in place
    pub fn shrink_bytes_in_place(
        &mut self,
        ptr: NonNull<u8>,
        old_layout: Layout,
        new_layout: Layout,
    ) -> bool {
        for page in self.bump_pages.iter().rev() {
            if page.owns(ptr) {
                return page.shrink_in_place(ptr, old_layout, new_layout);
            }
        }
        false
    }

    /// try to grow a raw allocation in place
    pub fn grow_bytes_in_place(
        &mut self,
        ptr: NonNull<u8>,
        old_layout: Layout,
        new_layout: Layout,
    ) -> bool {
        for page in self.bump_pages.iter().rev() {
            if page.owns(ptr) {
                return page.grow_in_place(ptr, old_layout, new_layout);
            }
        }
        false
    }

    /// Reclaim slot pool pages that became empty after a GC sweep.
    ///
    /// Empty pages are parked in a recycle list (up to `max_recycled`)
    /// to avoid global allocator round trips on the next allocation.
    pub fn drop_empty_pools(&mut self) {
        // Drain fully empty slot pools into the recycle list.
        for pool in self.slot_pools.extract_if(.., |p| p.run_drop_check()) {
            if self.recycled_pools.len() < self.max_recycled {
                pool.reset();
                self.recycled_pools.push(pool);
            } else {
                self.current_heap_size = self.current_heap_size.saturating_sub(pool.layout.size());
            }
        }

        // Bump pages have no size class affinity so we always free them.
        self.bump_pages.retain(|p| {
            if p.run_drop_check() {
                self.current_heap_size = self.current_heap_size.saturating_sub(p.layout.size());
                false
            } else {
                true
            }
        });

        // Reset all caches since pool indices are stale after extract_if.
        self.free_cache.set(usize::MAX);
        for cache in &self.alloc_cache {
            cache.set(usize::MAX);
        }

        self.rebuild_sorted_ranges();
    }
}
