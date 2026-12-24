//! [`AllocError`]: why `windowed` could not allocate.

/// Why an allocation failed, the same for every collector and heap.
///
/// Running out of memory is not one of them: like the standard
/// collections, the heaps abort through
/// [`handle_alloc_error`](rust_alloc::alloc::handle_alloc_error) when the
/// global allocator fails.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum AllocError {
    /// The context used up its allocation ids. Despite the name, this is
    /// not memory exhaustion, which aborts.
    OutOfMemory,
    /// The heap cannot place an object of this size and alignment.
    TooLarge {
        /// The requested size, in bytes, header included.
        size: usize,
        /// The requested alignment.
        align: usize,
    },
}

impl AllocError {
    /// [`TooLarge`](Self::TooLarge) for `layout`.
    pub(crate) fn too_large(layout: core::alloc::Layout) -> Self {
        Self::TooLarge {
            size: layout.size(),
            align: layout.align(),
        }
    }
}
