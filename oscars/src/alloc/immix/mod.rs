//! An Immix-style mark-region allocator, for experimentation.
//!
//! Objects of every size are bump-allocated, in allocation order, into holes:
//! runs of free 128-byte lines inside blocks (32 KiB by default). Unlike `mempool3`'s
//! size-class slabs, an object and the objects allocated right after it end
//! up next to each other whatever their sizes, which is the locality the
//! `heap-stats` layout model measured.
//!
//! - **Small** objects (up to a line) bump through the current hole; when it
//!   runs out the allocator moves to the next hole, then the next block with
//!   free lines.
//! - **Medium** objects (up to a quarter block) that do not fit the current
//!   hole go to a separate overflow region in an empty block, so they never
//!   make the small allocator skip a hole it could still fill.
//! - **Large** objects get their own allocation.
//!
//! Line occupancy is a mark-time product, as in Immix proper: allocating
//! records only where an object starts and ends, freeing only clears its
//! start, and [`drop_empty_pools`](ImmixHeap::drop_empty_pools) rebuilds
//! which lines are in use from the surviving objects once per collection.
//! Start and end bitmaps give an object's exact extent, so the allocator
//! needs no size from its caller, and conservative scanning can tell an
//! object start from an interior pointer.
//!
//! Non-moving: [`Evacuation`] is uninhabited, so a collector's compaction
//! pass never plans anything on this heap.
//!
//! The interface mirrors `mempool3::PoolAllocator` (`try_alloc`, `free_slot`,
//! `iter_live_slots`, `is_live_slot_start`, `drop_empty_pools`,
//! `pools_len`), so the `windowed` collector can run on either.

use core::ptr::NonNull;

use rust_alloc::alloc::{Layout, LayoutError, alloc, dealloc, handle_alloc_error};
use rust_alloc::vec::Vec;

mod block;

use block::Block;

#[cfg(test)]
mod tests;

/// Bytes per line, the unit of reuse.
pub const LINE: usize = 128;

/// Every object starts and ends on a granule boundary.
const GRANULE: usize = 8;

/// Default block size.
const DEFAULT_BLOCK_SIZE: usize = 32 * 1024;

/// Alignment of every block buffer. A type needing more is a large object.
const BLOCK_ALIGN: usize = 64;

/// Empty blocks kept for reuse rather than returned to the global allocator.
const MAX_RECYCLED_BLOCKS: usize = 4;

/// Marks a bump region with no block.
const NO_BLOCK: usize = usize::MAX;

#[derive(Debug, Clone)]
pub enum ImmixAllocError {
    LayoutError(LayoutError),
    OutOfMemory,
}

impl From<LayoutError> for ImmixAllocError {
    fn from(value: LayoutError) -> Self {
        Self::LayoutError(value)
    }
}

/// A bump region `[cursor, limit)` inside one block.
#[derive(Clone, Copy)]
struct Bump {
    block: usize,
    cursor: usize,
    limit: usize,
}

impl Bump {
    const EMPTY: Self = Self {
        block: NO_BLOCK,
        cursor: 0,
        limit: 0,
    };

    /// Claims `size` bytes at `align` if they fit.
    #[inline]
    fn claim(&mut self, size: usize, align: usize) -> Option<usize> {
        let addr = self.cursor.next_multiple_of(align);
        let end = addr.checked_add(size)?;
        if self.block == NO_BLOCK || end > self.limit {
            return None;
        }
        self.cursor = end;
        Some(addr)
    }
}

/// A large object: its own allocation.
struct Large {
    ptr: NonNull<u8>,
    layout: Layout,
}

/// The Immix heap.
pub struct ImmixHeap {
    block_size: usize,
    blocks: Vec<Block>,
    /// `(base, end, block index)`, sorted by base, for address lookup.
    sorted: Vec<(usize, usize, usize)>,
    /// Where small objects, and medium ones that fit, are bumped.
    small: Bump,
    /// Overflow region for medium objects that do not fit `small`.
    medium: Bump,
    /// Blocks with free lines not yet bumped through since the last
    /// collection, highest address first so `pop` takes the lowest.
    recyclable: Vec<usize>,
    /// Empty blocks kept for reuse.
    recycled: Vec<Block>,
    /// Large objects, sorted by address.
    large: Vec<Large>,
    /// Bytes held from the global allocator.
    heap_size: usize,
}

impl Default for ImmixHeap {
    fn default() -> Self {
        Self {
            block_size: DEFAULT_BLOCK_SIZE,
            blocks: Vec::new(),
            sorted: Vec::new(),
            small: Bump::EMPTY,
            medium: Bump::EMPTY,
            recyclable: Vec::new(),
            recycled: Vec::new(),
            large: Vec::new(),
            heap_size: 0,
        }
    }
}

impl ImmixHeap {
    /// Sets the block size, rounded down to whole lines (at least four).
    #[must_use]
    pub fn with_page_size(mut self, block_size: usize) -> Self {
        self.block_size = (block_size / LINE).max(4) * LINE;
        self
    }

    /// Objects larger than this get their own allocation.
    #[inline]
    fn large_threshold(&self) -> usize {
        self.block_size / 4
    }

    /// Blocks plus large objects.
    #[must_use]
    pub fn pools_len(&self) -> usize {
        self.blocks.len() + self.large.len()
    }

    /// Bytes held from the global allocator, including recycled blocks.
    #[must_use]
    pub fn heap_size(&self) -> usize {
        self.heap_size
    }

    /// Moves `value` into the heap.
    ///
    /// # Errors
    /// [`ImmixAllocError`] if the layout is invalid or memory runs out.
    pub fn try_alloc<T>(&mut self, value: T) -> Result<NonNull<T>, ImmixAllocError> {
        let layout = Layout::new::<T>();
        let ptr = self.alloc_layout(layout)?.cast::<T>();
        // SAFETY: freshly claimed, sized and aligned for `T`.
        unsafe { ptr.write(value) };
        Ok(ptr)
    }

    /// Claims uninitialised space for `layout`; oversized layouts get their
    /// own allocation.
    pub(crate) fn alloc_layout(&mut self, layout: Layout) -> Result<NonNull<u8>, ImmixAllocError> {
        let size = layout.size().max(1).next_multiple_of(GRANULE);
        let align = layout.align().max(GRANULE);
        if size > self.large_threshold() || align > BLOCK_ALIGN {
            return self.alloc_large(Layout::from_size_align(size, align)?);
        }
        if let Some(addr) = self.small.claim(size, align) {
            return Ok(self.place(self.small.block, addr, size));
        }
        if size > LINE {
            return self.alloc_medium(size, align);
        }
        loop {
            self.next_small_hole()?;
            if let Some(addr) = self.small.claim(size, align) {
                return Ok(self.place(self.small.block, addr, size));
            }
        }
    }

    fn place(&mut self, block: usize, addr: usize, size: usize) -> NonNull<u8> {
        let block = &mut self.blocks[block];
        block.place(addr, size);
        block.ptr_at(addr)
    }

    /// Moves `small` to the next hole: later in its block, else the first
    /// hole of the next block with free lines, else a fresh block.
    fn next_small_hole(&mut self) -> Result<(), ImmixAllocError> {
        if self.small.block != NO_BLOCK {
            let block = &self.blocks[self.small.block];
            let from = (self.small.limit - block.base()) / LINE;
            if let Some((first, end)) = block.next_hole(from) {
                self.small.cursor = block.base() + first * LINE;
                self.small.limit = block.base() + end * LINE;
                return Ok(());
            }
        }
        let index = match self.recyclable.pop() {
            Some(index) => index,
            None => self.new_block()?,
        };
        let block = &self.blocks[index];
        let (first, end) = block
            .next_hole(0)
            .expect("recyclable and fresh blocks have a free line");
        self.small = Bump {
            block: index,
            cursor: block.base() + first * LINE,
            limit: block.base() + end * LINE,
        };
        Ok(())
    }

    /// Medium objects that do not fit the current small hole go to an
    /// overflow region in an empty block.
    fn alloc_medium(&mut self, size: usize, align: usize) -> Result<NonNull<u8>, ImmixAllocError> {
        if let Some(addr) = self.medium.claim(size, align) {
            return Ok(self.place(self.medium.block, addr, size));
        }
        let index = self.new_block()?;
        let base = self.blocks[index].base();
        self.medium = Bump {
            block: index,
            cursor: base,
            limit: base + self.block_size,
        };
        let addr = self
            .medium
            .claim(size, align)
            .expect("a medium object fits an empty block");
        Ok(self.place(index, addr, size))
    }

    fn alloc_large(&mut self, layout: Layout) -> Result<NonNull<u8>, ImmixAllocError> {
        // SAFETY: `layout` has a non-zero size.
        let ptr = unsafe { alloc(layout) };
        let Some(ptr) = NonNull::new(ptr) else {
            handle_alloc_error(layout)
        };
        let at = self.large.partition_point(|l| l.ptr < ptr);
        self.large.insert(at, Large { ptr, layout });
        self.heap_size += layout.size();
        Ok(ptr)
    }

    /// An empty block, recycled if one is kept, else freshly allocated.
    fn new_block(&mut self) -> Result<usize, ImmixAllocError> {
        let block = match self.recycled.pop() {
            Some(block) => block,
            None => {
                let block = Block::try_new(self.block_size)?;
                self.heap_size += block.layout.size();
                block
            }
        };
        let index = self.blocks.len();
        let at = self
            .sorted
            .partition_point(|&(base, _, _)| base < block.base());
        self.sorted.insert(at, (block.base(), block.end(), index));
        self.blocks.push(block);
        Ok(index)
    }

    /// The block whose buffer contains `addr`.
    fn block_index(&self, addr: usize) -> Option<usize> {
        let at = self.sorted.partition_point(|&(base, _, _)| base <= addr);
        let &(_, end, index) = self.sorted.get(at.checked_sub(1)?)?;
        (addr < end).then_some(index)
    }

    fn large_index(&self, addr: usize) -> Option<usize> {
        self.large
            .binary_search_by_key(&addr, |l| l.ptr.addr().get())
            .ok()
    }

    /// Frees the object at `ptr` without running its destructor. Returns
    /// `false` if no object starts there (a double free).
    pub fn free_slot(&mut self, ptr: NonNull<u8>) -> bool {
        let addr = ptr.addr().get();
        if let Some(index) = self.block_index(addr) {
            return self.blocks[index].remove(addr);
        }
        let Some(index) = self.large_index(addr) else {
            return false;
        };
        let large = self.large.remove(index);
        // SAFETY: allocated in `alloc_large` with this layout.
        unsafe { dealloc(large.ptr.as_ptr(), large.layout) };
        self.heap_size -= large.layout.size();
        true
    }

    /// Every allocated object: blocks in creation order, each in address
    /// order, then large objects.
    pub fn iter_live_slots(&self) -> impl Iterator<Item = NonNull<u8>> + '_ {
        self.blocks
            .iter()
            .flat_map(Block::objects)
            .chain(self.large.iter().map(|l| l.ptr))
    }

    /// Whether `addr` is exactly the start of an allocated object.
    #[must_use]
    pub fn is_live_slot_start(&self, addr: usize) -> bool {
        match self.block_index(addr) {
            Some(index) => self.blocks[index].is_object_start(addr),
            None => self.large_index(addr).is_some(),
        }
    }

    /// The object starting exactly at `addr`, as a pointer derived from its
    /// block or allocation, so it can be dereferenced even when `addr` came
    /// from an integer (a conservatively scanned word).
    #[must_use]
    pub fn live_slot_at(&self, addr: usize) -> Option<NonNull<u8>> {
        match self.block_index(addr) {
            Some(index) => {
                let block = &self.blocks[index];
                block.is_object_start(addr).then(|| block.ptr_at(addr))
            }
            None => self.large_index(addr).map(|index| self.large[index].ptr),
        }
    }

    /// Ends a collection: rebuilds every block's line occupancy from the
    /// objects still allocated, releases blocks with none left, and restarts
    /// allocation from the lowest-addressed block with free lines. Call
    /// after a sweep has freed the dead objects.
    pub fn drop_empty_pools(&mut self) {
        for mut block in self.blocks.extract_if(.., |b| b.live == 0) {
            if self.recycled.len() < MAX_RECYCLED_BLOCKS {
                block.clear();
                self.recycled.push(block);
            } else {
                self.heap_size -= block.layout.size();
            }
        }
        for block in &mut self.blocks {
            block.rebuild_lines();
        }
        self.sorted.clear();
        self.sorted.extend(
            self.blocks
                .iter()
                .enumerate()
                .map(|(i, b)| (b.base(), b.end(), i)),
        );
        self.sorted.sort_unstable_by_key(|&(base, _, _)| base);
        self.recyclable.clear();
        self.recyclable.extend(
            self.sorted
                .iter()
                .rev()
                .filter(|&&(_, _, i)| self.blocks[i].used_lines() < self.blocks[i].line_count())
                .map(|&(_, _, i)| i),
        );
        self.small = Bump::EMPTY;
        self.medium = Bump::EMPTY;
    }

    /// Never plans anything: this heap does not move objects.
    #[must_use]
    pub fn plan_evacuation(
        &self,
        _max_live_percent: usize,
        _movable: impl Fn(NonNull<u8>) -> bool,
    ) -> Option<Evacuation> {
        None
    }

    pub fn evacuation_sources(&self, evacuation: &Evacuation) -> core::iter::Empty<NonNull<u8>> {
        match *evacuation {}
    }

    /// # Errors
    /// Never returns: no [`Evacuation`] can exist.
    pub fn evacuate(
        &mut self,
        evacuation: &mut Evacuation,
        _ptr: NonNull<u8>,
    ) -> Result<NonNull<u8>, ImmixAllocError> {
        match *evacuation {}
    }

    pub fn finish_evacuation(&mut self, evacuation: &Evacuation) {
        match *evacuation {}
    }
}

impl Drop for ImmixHeap {
    fn drop(&mut self) {
        for large in &self.large {
            // SAFETY: allocated in `alloc_large` with this layout.
            unsafe { dealloc(large.ptr.as_ptr(), large.layout) };
        }
    }
}

/// Uninhabited: the Immix heap is non-moving, so an evacuation plan can
/// never exist. Present so a compacting collector compiles against either
/// heap.
pub enum Evacuation {}

impl Evacuation {
    #[must_use]
    pub fn forward(&self, _ptr: NonNull<u8>) -> Option<NonNull<u8>> {
        match *self {}
    }

    pub fn moved_sources(&self) -> core::iter::Empty<NonNull<u8>> {
        match *self {}
    }

    #[must_use]
    pub fn kept_unmovable(&self) -> usize {
        match *self {}
    }
}

/// Occupancy of one block, or of one large object, for diagnostics. Lines
/// play the part `mempool3`'s slots do.
#[cfg(feature = "heap-stats")]
#[derive(Debug, Clone, Copy)]
pub struct PoolOccupancy {
    pub slot_size: usize,
    pub slot_count: usize,
    pub live: usize,
    pub bytes: usize,
}

#[cfg(feature = "heap-stats")]
impl ImmixHeap {
    /// Per block: lines in use out of lines total. Per large object: one
    /// slot of its own size.
    pub fn pool_occupancy(&self) -> impl Iterator<Item = PoolOccupancy> + '_ {
        self.blocks
            .iter()
            .map(|b| PoolOccupancy {
                slot_size: LINE,
                slot_count: b.line_count(),
                live: b.used_lines(),
                bytes: b.layout.size(),
            })
            .chain(self.large.iter().map(|l| PoolOccupancy {
                slot_size: l.layout.size(),
                slot_count: 1,
                live: 1,
                bytes: l.layout.size(),
            }))
    }

    /// The owning region's index and its "class": `LINE` for every block,
    /// so all small and medium objects count as one class.
    pub(crate) fn locate(&self, ptr: NonNull<u8>) -> Option<(usize, usize)> {
        let addr = ptr.addr().get();
        if let Some(index) = self.block_index(addr) {
            return Some((index, LINE));
        }
        let index = self.large_index(addr)?;
        Some((self.blocks.len() + index, self.large[index].layout.size()))
    }
}
