//! One Immix block: a buffer divided into lines, with the metadata that
//! records which lines are in use and where each object starts and ends.

use core::ptr::NonNull;

use rust_alloc::alloc::{Layout, alloc, dealloc, handle_alloc_error};
use rust_alloc::boxed::Box;
use rust_alloc::vec;

use super::{BLOCK_ALIGN, GRANULE, ImmixAllocError, LINE};

/// Granules per line. A line's granule bits sit inside one bitmap word.
const LINE_GRANULES: usize = LINE / GRANULE;
const _: () = assert!(64 % LINE_GRANULES == 0);

/// A block of `LINE`-sized lines.
///
/// Line occupancy is not tracked as objects come and go. Allocation only
/// records where an object starts and ends, freeing only clears its start,
/// and [`rebuild_lines`](Self::rebuild_lines) recomputes which lines are in
/// use from the objects still allocated, once per collection. Until the
/// next rebuild, the allocator only hands out space from holes it has not
/// yet bumped through, so nothing is handed out twice.
pub(crate) struct Block {
    buffer: NonNull<u8>,
    pub(crate) layout: Layout,
    /// Whether any allocated object overlaps each line, as of the last
    /// [`rebuild_lines`](Self::rebuild_lines).
    line_used: Box<[bool]>,
    /// One bit per granule: an object starts here.
    starts: Box<[u64]>,
    /// One bit per granule: an object's last granule. A freed object's end
    /// bit may linger in a line that is still in use; it is wiped once the
    /// line becomes free, before any of it is reused, so it can never fall
    /// inside an allocated object.
    ends: Box<[u64]>,
    /// Objects currently allocated in this block.
    pub(crate) live: usize,
}

impl Block {
    pub(crate) fn try_new(size: usize) -> Result<Self, ImmixAllocError> {
        debug_assert_eq!(size % LINE, 0, "block size must be a whole number of lines");
        let layout = Layout::from_size_align(size, BLOCK_ALIGN)?;
        // SAFETY: `layout` has a non-zero size.
        let buffer = unsafe { alloc(layout) };
        let Some(buffer) = NonNull::new(buffer) else {
            handle_alloc_error(layout)
        };
        let granule_words = (size / GRANULE).div_ceil(64);
        Ok(Self {
            buffer,
            layout,
            line_used: vec![false; size / LINE].into_boxed_slice(),
            starts: vec![0; granule_words].into_boxed_slice(),
            ends: vec![0; granule_words].into_boxed_slice(),
            live: 0,
        })
    }

    #[inline]
    pub(crate) fn base(&self) -> usize {
        self.buffer.addr().get()
    }

    #[inline]
    pub(crate) fn end(&self) -> usize {
        self.base() + self.layout.size()
    }

    #[inline]
    pub(crate) fn line_count(&self) -> usize {
        self.line_used.len()
    }

    /// Lines in use as of the last rebuild.
    pub(crate) fn used_lines(&self) -> usize {
        self.line_used.iter().filter(|&&used| used).count()
    }

    /// The address `addr` as a pointer carrying this block's provenance.
    #[inline]
    pub(crate) fn ptr_at(&self, addr: usize) -> NonNull<u8> {
        debug_assert!(addr >= self.base() && addr < self.end());
        // SAFETY: in bounds of the block's buffer, so non-null.
        unsafe { self.buffer.add(addr - self.base()) }
    }

    /// Records an object of `size` bytes at `addr`, which the caller has
    /// claimed from a hole.
    #[inline]
    pub(crate) fn place(&mut self, addr: usize, size: usize) {
        let offset = addr - self.base();
        set_bit(&mut self.starts, offset / GRANULE);
        set_bit(&mut self.ends, (offset + size) / GRANULE - 1);
        self.live += 1;
    }

    /// Frees the object starting at `addr`. Its lines are reclaimed at the
    /// next rebuild. Returns `false` if no object starts there.
    #[inline]
    pub(crate) fn remove(&mut self, addr: usize) -> bool {
        if !self.is_object_start(addr) {
            return false;
        }
        let granule = (addr - self.base()) / GRANULE;
        clear_bit(&mut self.starts, granule);
        self.live -= 1;
        true
    }

    /// Whether an object starts exactly at `addr`.
    pub(crate) fn is_object_start(&self, addr: usize) -> bool {
        if addr < self.base() || addr >= self.end() {
            return false;
        }
        let offset = addr - self.base();
        offset.is_multiple_of(GRANULE) && test_bit(&self.starts, offset / GRANULE)
    }

    /// Every allocated object, in address order.
    pub(crate) fn objects(&self) -> impl Iterator<Item = NonNull<u8>> + '_ {
        start_granules(&self.starts).map(move |g| self.ptr_at(self.base() + g * GRANULE))
    }

    /// Recomputes which lines are in use from the objects still allocated,
    /// and wipes the end bits left in lines that are now free.
    pub(crate) fn rebuild_lines(&mut self) {
        self.line_used.fill(false);
        for first in start_granules(&self.starts) {
            let last =
                next_set_bit(&self.ends, first).expect("every allocated object has an end bit");
            for line in first / LINE_GRANULES..=last / LINE_GRANULES {
                self.line_used[line] = true;
            }
        }
        for (line, _) in self
            .line_used
            .iter()
            .enumerate()
            .filter(|&(_, &used)| !used)
        {
            let first = line * LINE_GRANULES;
            let mask = (u64::MAX >> (64 - LINE_GRANULES)) << (first % 64);
            self.ends[first / 64] &= !mask;
        }
    }

    /// Returns the block to its freshly allocated state, for reuse.
    pub(crate) fn clear(&mut self) {
        debug_assert_eq!(self.live, 0, "only an empty block is reused");
        self.line_used.fill(false);
        self.starts.fill(0);
        self.ends.fill(0);
    }

    /// The first run of free lines at or after line `from`, as
    /// `(first, end)` line indices with `end` exclusive.
    pub(crate) fn next_hole(&self, from: usize) -> Option<(usize, usize)> {
        let lines = &self.line_used;
        let start = (from..lines.len()).find(|&l| !lines[l])?;
        let end = (start..lines.len())
            .find(|&l| lines[l])
            .unwrap_or(lines.len());
        Some((start, end))
    }
}

impl Drop for Block {
    fn drop(&mut self) {
        // SAFETY: allocated in `try_new` with this layout.
        unsafe { dealloc(self.buffer.as_ptr(), self.layout) };
    }
}

#[inline]
fn set_bit(words: &mut [u64], bit: usize) {
    words[bit / 64] |= 1 << (bit % 64);
}

#[inline]
fn clear_bit(words: &mut [u64], bit: usize) {
    words[bit / 64] &= !(1 << (bit % 64));
}

#[inline]
fn test_bit(words: &[u64], bit: usize) -> bool {
    words[bit / 64] & (1 << (bit % 64)) != 0
}

/// The first set bit at or after `from`.
fn next_set_bit(words: &[u64], from: usize) -> Option<usize> {
    let mut w = from / 64;
    let mut word = *words.get(w)? & (u64::MAX << (from % 64));
    loop {
        if word != 0 {
            return Some(w * 64 + word.trailing_zeros() as usize);
        }
        w += 1;
        word = *words.get(w)?;
    }
}

/// Indices of the set bits in a bitmap, lowest first.
fn start_granules(words: &[u64]) -> impl Iterator<Item = usize> + '_ {
    words
        .iter()
        .enumerate()
        .flat_map(|(w, &word)| BitIter(word).map(move |bit| w * 64 + bit))
}

/// Indices of the set bits in a word, lowest first.
struct BitIter(u64);

impl Iterator for BitIter {
    type Item = usize;

    #[inline]
    fn next(&mut self) -> Option<usize> {
        if self.0 == 0 {
            return None;
        }
        let bit = self.0.trailing_zeros() as usize;
        self.0 &= self.0 - 1;
        Some(bit)
    }
}
