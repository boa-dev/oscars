use core::{cell::Cell, marker::PhantomData, ptr::NonNull};

use rust_alloc::alloc::{Layout, alloc, dealloc, handle_alloc_error};

use crate::alloc::mempool3::PoolAllocError;

/// transparent wrapper around a GC value
/// liveness is tracked by the pool bitmap
#[derive(Debug)]
#[repr(transparent)]
pub struct PoolItem<T: ?Sized>(pub T);

impl<T: ?Sized> PoolItem<T> {
    pub fn value(&self) -> &T {
        &self.0
    }

    pub fn as_ptr(&mut self) -> *mut T {
        &mut self.0 as *mut T
    }
}

/// type erased pointer into a pool slot
/// `'pool` prevents outliving the allocator
#[derive(Debug, Clone, Copy)]
#[repr(transparent)]
pub struct ErasedPoolPointer<'pool>(NonNull<u8>, PhantomData<&'pool ()>);

impl<'pool> ErasedPoolPointer<'pool> {
    pub fn as_ptr(&self) -> NonNull<u8> {
        self.0
    }

    /// retype this pointer
    ///
    /// # Safety
    /// caller must ensure `T` matches the original allocation
    pub unsafe fn to_typed_pool_pointer<T>(self) -> PoolPointer<'pool, T> {
        PoolPointer(self.0.cast::<PoolItem<T>>(), PhantomData)
    }

    pub fn as_non_null(&self) -> NonNull<u8> {
        self.0
    }

    /// extend the lifetime of this erased pool pointer to 'static
    //
    // SAFETY: same as PoolPointer::extend_lifetime
    pub(crate) unsafe fn extend_lifetime(self) -> ErasedPoolPointer<'static> {
        ErasedPoolPointer(self.0, PhantomData)
    }
}

/// typed pointer into a pool slot
#[repr(transparent)]
pub struct PoolPointer<'pool, T: ?Sized>(NonNull<PoolItem<T>>, PhantomData<(&'pool (), *mut T)>);

impl<'pool, T: ?Sized> core::fmt::Debug for PoolPointer<'pool, T> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "PoolPointer({:p})", self.0.as_ptr())
    }
}

impl<'pool, T: ?Sized> Clone for PoolPointer<'pool, T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<'pool, T: ?Sized> Copy for PoolPointer<'pool, T> {}

impl<'pool, T: ?Sized> PoolPointer<'pool, T> {
    pub fn as_inner_ref(&self) -> &'pool T
    where
        T: 'pool,
    {
        // SAFETY: pointer is valid and properly aligned
        unsafe { &(*self.0.as_ptr()).0 }
    }

    pub fn as_ptr(&self) -> NonNull<PoolItem<T>> {
        self.0
    }

    pub fn to_erased(self) -> ErasedPoolPointer<'pool> {
        ErasedPoolPointer(self.0.cast::<u8>(), PhantomData)
    }

    /// Extend the lifetime to 'static for collector owned pools
    ///
    /// # Safety
    /// Caller must ensure the pool outlives any usage of the returned pointer.
    /// Made public to support GC collectors outside the oscars crate that own
    /// a PoolAllocator and need to store pointers with extended lifetimes
    pub unsafe fn extend_lifetime(self) -> PoolPointer<'static, T> {
        PoolPointer(self.0, PhantomData)
    }
}

impl<'pool, T: ?Sized> PoolPointer<'pool, T> {
    pub(crate) unsafe fn from_raw(raw: NonNull<PoolItem<T>>) -> Self {
        Self(raw, PhantomData)
    }
}

// ==== SlotPool ==== //
impl core::fmt::Debug for SlotPool {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SlotPool")
            .field("slot_size", &self.slot_size)
            .field("slot_count", &self.slot_count)
            .field("layout", &self.layout)
            .field("bitmap_bytes", &self.bitmap_bytes)
            .field("bump", &self.bump.get())
            .field("live", &self.live.get())
            .finish()
    }
}

/// fixed size slot pool with the layout: `[ bitmap ][ slots ]`
///
/// The bitmap tracks live slots. Freed slots are reused lowest address
/// first, by scanning the bitmap upward from `next_free`, so objects
/// allocated together after a sweep still end up next to each other, rather
/// than scattered in the reverse of the order they died.
///
/// Alignment invariant: `buffer` is aligned to `align`, `bitmap_bytes` is a
/// multiple of `align`, and `slot_size` is a multiple of `align`. Together
/// these make every slot address `align`-aligned.
pub(crate) struct SlotPool {
    pub(crate) slot_size: usize,
    pub(crate) slot_count: usize,
    /// Alignment guaranteed for every slot in this pool.
    pub(crate) align: usize,
    pub(crate) layout: Layout,
    pub(crate) buffer: NonNull<u8>,
    pub(crate) bitmap_bytes: usize,
    pub(crate) bump: Cell<usize>,
    // every slot below this index is known to be allocated
    pub(crate) next_free: Cell<usize>,
    // occupied slot count, kept in sync with the bitmap by alloc_slot/free_slot
    pub(crate) live: Cell<usize>,
}

impl SlotPool {
    /// `align` is the alignment every slot must satisfy. `slot_size` MUST be
    /// a multiple of it; `PoolAllocator` guarantees that by choosing a size
    /// class which divides evenly.
    pub fn try_init(
        slot_size: usize,
        total_capacity: usize,
        align: usize,
    ) -> Result<Self, PoolAllocError> {
        assert!(align.is_power_of_two(), "align must be a power of two");
        assert_eq!(
            slot_size % align,
            0,
            "slot_size {slot_size} must be a multiple of align {align}, \
             otherwise consecutive slots drift out of alignment"
        );
        // TODO: We should really test this more against different slot sizes
        // and capacities to ensure that we are not violating any layouts

        // TODO: prove this is fine on i686
        const ROUNDING_BITS: usize = 64;

        const BYTES_FOR_ROUNDING_BITS: usize = 64 / 8;

        // We need to calculate our bitmap size and subtract it from the capacity to
        // create our slot pool.
        //
        // The general layout will look like the below diagram:
        //
        // +------------------------------------------------+
        // | bitmap    |                slots               |
        // +------------------------------------------------+
        //
        // Example: 512 capacity and 16 slot size
        //
        // Calculate a slot estimate of 32:
        //
        // 512 / 16 = 32.
        //
        // Calculate the bitmap bytes of 8.
        //
        // (32 / 64 rounded towards infinity) * 8 = 8
        //
        // Calculate the actual slot area and slot count of 504 and 31
        //
        // 512 - 8 = 504; 504 / 16 = 31
        //
        let estimated_slot_count = total_capacity / slot_size;
        // NOTE: Round the bitmap to the necessary bytes based on 64 bits
        //
        // For 32 estimated slots => 32 / 64 = 1 * 8 = 8 bitmap bytes
        // For 65 estamated slots => 65 / 64 = 2 * 8 = 16 bitemap bytes
        // For 129 estimated slots => 129 / 64 = 3 * 8 = 24 bitmap bytes
        //
        // ... so on and so forth
        //
        // The bitmap is then padded up to `align`, so that `slot_base`
        // (= buffer + bitmap_bytes) is itself `align`-aligned. A bare
        // multiple of 8 is what put every slot of the 96-byte class at
        // `addr % 16 == 8` (allocator_review.md X-2).
        let bitmap_bytes = estimated_slot_count
            .div_ceil(ROUNDING_BITS)
            .saturating_mul(BYTES_FOR_ROUNDING_BITS)
            .next_multiple_of(align);
        let slot_area = total_capacity.saturating_sub(bitmap_bytes);
        let slot_count = slot_area / slot_size;

        // The buffer must satisfy the slot alignment, and be at least `u64`
        // aligned so the bitmap chunks are well-formed.
        let buffer_align = align.max(core::mem::align_of::<u64>());
        let layout = Layout::from_size_align(total_capacity, buffer_align)
            .map_err(PoolAllocError::LayoutError)?;

        // SAFETY: allocating with a valid Layout
        let buffer = unsafe {
            let ptr = alloc(layout);
            let Some(nn) = NonNull::new(ptr) else {
                handle_alloc_error(layout)
            };
            nn
        };

        // zero the bitmap
        // SAFETY: buffer is valid for at least `bitmap_bytes`
        unsafe {
            core::ptr::write_bytes(buffer.as_ptr(), 0, bitmap_bytes);
        }

        Ok(Self {
            slot_size,
            slot_count,
            align,
            layout,
            buffer,
            bitmap_bytes,
            bump: Cell::new(0),
            next_free: Cell::new(0),
            live: Cell::new(0),
        })
    }

    #[inline]
    fn slot_base(&self) -> *mut u8 {
        // SAFETY: adding bitmap_bytes is within the buffer bounds
        unsafe { self.buffer.as_ptr().add(self.bitmap_bytes) }
    }

    #[inline]
    pub(crate) fn slot_ptr(&self, i: usize) -> NonNull<u8> {
        // SAFETY: adding i * slot_size is within the buffer bounds
        let ptr = unsafe { self.slot_base().add(i * self.slot_size) };
        // SAFETY: ptr is derived from a NonNull base and cannot be null
        unsafe { NonNull::new_unchecked(ptr) }
    }

    #[inline]
    pub(crate) fn slot_index(&self, ptr: NonNull<u8>) -> usize {
        let base = self.slot_base() as usize;
        let addr = ptr.as_ptr() as usize;
        (addr - base) / self.slot_size
    }

    #[inline]
    pub(crate) fn owns(&self, ptr: NonNull<u8>) -> bool {
        let buf_start = self.slot_base() as usize;
        let buf_end = buf_start + self.slot_count * self.slot_size;
        let addr = ptr.as_ptr() as usize;
        addr >= buf_start && addr < buf_end
    }

    #[inline]
    fn bitmap_chunk(&self, i: usize) -> &Cell<u64> {
        // SAFETY: pointer addition and cast are within the bitmap bounds
        unsafe { &*(self.buffer.as_ptr().add((i / 64) * 8) as *const Cell<u64>) }
    }

    #[inline]
    fn bitmap_set(&self, i: usize) {
        let chunk = self.bitmap_chunk(i);
        chunk.set(chunk.get() | (1u64 << (i % 64)));
    }

    #[inline]
    fn bitmap_is_set(&self, i: usize) -> bool {
        self.bitmap_chunk(i).get() & (1u64 << (i % 64)) != 0
    }

    #[inline]
    fn bitmap_clear(&self, i: usize) {
        let chunk = self.bitmap_chunk(i);
        chunk.set(chunk.get() & !(1u64 << (i % 64)));
    }

    /// returns the `(slot_base, slot_end)` address range owned by this pool
    ///
    /// used by `PoolAllocator` to build the O(log n) pool lookup index
    #[inline]
    pub(crate) fn slot_range(&self) -> (usize, usize) {
        let base = self.slot_base() as usize;
        let end = base + self.slot_count * self.slot_size;
        (base, end)
    }

    /// Allocates the lowest free slot, or returns `None` if the pool is full.
    #[inline]
    pub fn alloc_slot(&self) -> Option<NonNull<u8>> {
        let bump = self.bump.get();
        // Reuse a freed slot below the bump line, a bitmap word at a time.
        let mut i = self.next_free.get();
        while i < bump {
            // Bits below `i` in this word are known taken.
            let word = self.bitmap_chunk(i).get() | ((1u64 << (i % 64)) - 1);
            if word != u64::MAX {
                let idx = (i - i % 64) + (!word).trailing_zeros() as usize;
                if idx >= bump {
                    break;
                }
                self.bitmap_set(idx);
                self.live.set(self.live.get() + 1);
                self.next_free.set(idx + 1);
                return Some(self.slot_ptr(idx));
            }
            i = i - i % 64 + 64;
        }

        if bump >= self.slot_count {
            self.next_free.set(bump);
            return None;
        }
        self.bump.set(bump + 1);
        self.next_free.set(bump + 1);
        self.bitmap_set(bump);
        self.live.set(self.live.get() + 1);
        Some(self.slot_ptr(bump))
    }

    /// Returns a slot to the pool.
    ///
    /// Returns `false` if the slot was already vacant — a double free, an
    /// O(1) bitmap check (allocator_review.md X-4).
    #[inline]
    pub fn free_slot(&self, ptr: NonNull<u8>) -> bool {
        let idx = self.slot_index(ptr);
        if idx >= self.slot_count || !self.bitmap_is_set(idx) {
            return false;
        }
        self.bitmap_clear(idx);
        if idx < self.next_free.get() {
            self.next_free.set(idx);
        }
        self.live.set(self.live.get() - 1);
        true
    }

    /// Iterates over all live (allocated) slot pointers in this pool.
    pub(crate) fn iter_live(&self) -> impl Iterator<Item = NonNull<u8>> + '_ {
        (0..self.slot_count).filter_map(move |i| {
            let chunk = self.bitmap_chunk(i);
            if chunk.get() & (1u64 << (i % 64)) != 0 {
                Some(self.slot_ptr(i))
            } else {
                None
            }
        })
    }

    /// Whether `addr` is exactly the start of a live slot in this pool.
    ///
    /// Exact-match only: interior addresses are rejected. Used for
    /// conservative root scanning, where an arbitrary word must be
    /// classified without dereferencing it.
    pub(crate) fn is_live_slot_start(&self, addr: usize) -> bool {
        let base = self.slot_base() as usize;
        if addr < base {
            return false;
        }
        let offset = addr - base;
        if !offset.is_multiple_of(self.slot_size) {
            return false;
        }
        let i = offset / self.slot_size;
        if i >= self.slot_count {
            return false;
        }
        self.bitmap_chunk(i).get() & (1u64 << (i % 64)) != 0
    }

    /// The live slot starting exactly at `addr`, as a pointer derived from
    /// this pool's buffer.
    pub(crate) fn live_slot_at(&self, addr: usize) -> Option<NonNull<u8>> {
        let base = self.slot_base() as usize;
        let offset = addr.checked_sub(base)?;
        let i = offset / self.slot_size;
        (offset.is_multiple_of(self.slot_size) && i < self.slot_count && self.bitmap_is_set(i))
            .then(|| self.slot_ptr(i))
    }

    /// returns true when the pool is empty and safe to drop
    /// `live` tracks the count, so no bitmap scan is needed
    pub fn run_drop_check(&self) -> bool {
        self.live.get() == 0
    }

    /// Reset this pool to the empty state it had after `try_init`, reusing the
    /// existing OS buffer. Must only be called when `run_drop_check()` is true.
    ///
    /// After `reset()` the pool is ready for `alloc_slot` without any further
    /// OS interaction, avoiding a round trip through the global allocator.
    pub fn reset(&self) {
        debug_assert_eq!(
            self.live.get(),
            0,
            "reset() called on a non-empty SlotPool (live = {})",
            self.live.get()
        );
        // Clear the bitmap so all slots become free again.
        //
        // SAFETY: buffer is valid for at least `bitmap_bytes` and was
        // originally zero initialised in try_init with the same length.
        unsafe {
            core::ptr::write_bytes(self.buffer.as_ptr(), 0, self.bitmap_bytes);
        }
        self.bump.set(0);
        self.next_free.set(0);
    }
}

impl Drop for SlotPool {
    fn drop(&mut self) {
        // SAFETY: buffer was allocated with the same layout by the global allocator
        unsafe { dealloc(self.buffer.as_ptr(), self.layout) };
    }
}

// ==== BumpPage ==== //

/// pure bump allocator for raw bytes with a linear pointer over a buffer
/// no per allocation tracking, the whole page is dropped when empty
#[derive(Debug)]
pub(crate) struct BumpPage {
    pub(crate) layout: Layout,
    pub(crate) buffer: NonNull<u8>,
    pub(crate) bump: Cell<usize>,
    // number of live allocations on this page, when hits 0 the page
    // is eligible for reclamation by drop_empty_pools
    pub(crate) active_allocs: Cell<usize>,
}

impl BumpPage {
    pub fn try_init(total_capacity: usize, max_align: usize) -> Result<Self, PoolAllocError> {
        let layout = Layout::from_size_align(total_capacity, max_align)
            .map_err(PoolAllocError::LayoutError)?;

        // SAFETY: allocating with a valid Layout
        let buffer = unsafe {
            let ptr = alloc(layout);
            let Some(nn) = NonNull::new(ptr) else {
                handle_alloc_error(layout)
            };
            nn
        };

        Ok(Self {
            layout,
            buffer,
            bump: Cell::new(0),
            active_allocs: Cell::new(0),
        })
    }

    pub fn try_alloc(&self, layout: Layout) -> Result<NonNull<[u8]>, PoolAllocError> {
        let size = layout.size();
        let align = layout.align();

        if align > self.layout.align() {
            return Err(PoolAllocError::AlignmentNotPossible);
        }

        // SAFETY: bump is within buffer bounds
        let current_ptr = unsafe { self.buffer.as_ptr().add(self.bump.get()) };
        let padding = current_ptr.align_offset(align);
        if padding == usize::MAX {
            return Err(PoolAllocError::AlignmentNotPossible);
        }
        let offset = self.bump.get() + padding;
        if offset + size > self.layout.size() {
            return Err(PoolAllocError::OutOfMemory);
        }

        self.bump.set(offset + size);
        self.active_allocs.set(self.active_allocs.get() + 1);

        // SAFETY: offset is within buffer bounds and derived from a NonNull base
        let ptr = unsafe { NonNull::new_unchecked(self.buffer.as_ptr().add(offset)) };
        Ok(NonNull::slice_from_raw_parts(ptr, size))
    }

    /// decrements the live allocation count
    /// the page is freed by `drop_empty_pools` when active_allocs hits zero
    pub fn dealloc(&self) {
        self.active_allocs
            .set(self.active_allocs.get().saturating_sub(1));
    }

    pub fn owns(&self, ptr: NonNull<u8>) -> bool {
        let start = self.buffer.as_ptr() as usize;
        let end = start + self.layout.size();
        let addr = ptr.as_ptr() as usize;
        addr >= start && addr < end
    }

    /// try to shrink the most recent allocation in place by rewinding the bump
    pub fn shrink_in_place(
        &self,
        ptr: NonNull<u8>,
        old_layout: Layout,
        new_layout: Layout,
    ) -> bool {
        let offset = ptr.as_ptr() as usize - self.buffer.as_ptr() as usize;
        if offset + old_layout.size() == self.bump.get() {
            self.bump.set(offset + new_layout.size());
            true
        } else {
            false
        }
    }

    /// try to grow the most recent allocation in place by extending the bump
    pub fn grow_in_place(&self, ptr: NonNull<u8>, old_layout: Layout, new_layout: Layout) -> bool {
        let offset = ptr.as_ptr() as usize - self.buffer.as_ptr() as usize;
        if offset + old_layout.size() == self.bump.get() {
            let new_end = offset + new_layout.size();
            if new_end <= self.layout.size() {
                self.bump.set(new_end);
                return true;
            }
        }
        false
    }

    /// returns true when all allocations on this page have been released.
    pub fn run_drop_check(&self) -> bool {
        self.active_allocs.get() == 0
    }
}

impl Drop for BumpPage {
    fn drop(&mut self) {
        // SAFETY: buffer was allocated with the same layout by the global allocator
        unsafe { dealloc(self.buffer.as_ptr(), self.layout) };
    }
}
