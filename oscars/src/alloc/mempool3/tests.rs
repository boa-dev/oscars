use core::cell::Cell;
use core::ptr::NonNull;
use rust_alloc::vec::Vec;

use crate::alloc::mempool3::PoolItem;

use super::{PoolAllocError, PoolAllocator};

/// Holes are refilled lowest address first, across bitmap words, so objects
/// allocated together land next to each other rather than in the reverse
/// of the order their predecessors died.
#[test]
fn freed_slots_are_reused_lowest_address_first() {
    let mut allocator = PoolAllocator::default().with_page_size(4096);
    let ptrs: Vec<NonNull<u8>> = (0u64..200)
        .map(|i| allocator.try_alloc(i).unwrap().as_ptr().cast::<u8>())
        .collect();
    // Freed out of order, in different bitmap words.
    for &i in &[130, 3, 70, 10] {
        assert!(allocator.free_slot(ptrs[i]));
    }
    let refilled: Vec<_> = (0u64..4)
        .map(|i| allocator.try_alloc(i).unwrap().as_ptr().addr())
        .collect();
    assert_eq!(refilled, [3, 10, 70, 130].map(|i| ptrs[i].addr()));
}

/// A pool whose every slot is freed is dropped by `drop_empty_pools`.
#[test]
fn a_pool_whose_slots_are_all_freed_is_dropped() {
    let mut allocator = PoolAllocator::default().with_page_size(4096);

    let ptrs: Vec<NonNull<PoolItem<u64>>> = (0u64..16)
        .map(|i| allocator.try_alloc(i).unwrap().as_ptr())
        .collect();
    assert_eq!(
        allocator.pools_len(),
        1,
        "precondition: one pool holds them all"
    );

    for ptr in ptrs {
        assert!(
            allocator.free_slot(ptr.cast::<u8>()),
            "a live slot is freed"
        );
    }
    allocator.drop_empty_pools();

    assert_eq!(
        allocator.pools_len(),
        0,
        "all-empty pool must be dropped by drop_empty_pools"
    );
}

#[test]
fn free_slot_typed_runs_the_destructor() {
    struct SetsFlag<'a>(&'a Cell<bool>);
    impl Drop for SetsFlag<'_> {
        fn drop(&mut self) {
            self.0.set(true);
        }
    }

    let dropped = Cell::new(false);
    let mut allocator = PoolAllocator::default();
    let item = allocator.try_alloc(SetsFlag(&dropped)).unwrap();
    assert_eq!(allocator.pools_len(), 1);

    // SAFETY: `item` is live and never used again.
    unsafe {
        allocator.free_slot_typed(item.as_ptr());
    }

    assert!(dropped.get(), "destructor must have run");
    assert_eq!(allocator.pools_len(), 1);
    allocator.drop_empty_pools();
    assert_eq!(allocator.pools_len(), 0, "empty pool must be reclaimed");
}

/// A pool's layout holds for any slot size, capacity and alignment: the
/// bitmap has a bit for every slot and keeps the slots after it aligned,
/// the slots fit the capacity, and no room for another slot is left over.
#[test]
fn slot_pool_layout_fits_bitmap_and_slots() {
    use crate::alloc::mempool3::alloc::SlotPool;

    // (slot size, capacity, alignment)
    let cases = [
        (16, 512, 8),
        (64, 512, 8),
        (256, 4096, 8),
        // More than 64 slots: a bitmap of several words.
        (8, 4096, 8),
        // 682 estimated slots: an 88-byte bitmap, padded to 96.
        (96, 65_536, 16),
        (32, 1024, 32),
        (64, 4096, 64),
    ];
    for (slot_size, capacity, align) in cases {
        let pool = SlotPool::try_init(slot_size, capacity, align).unwrap();
        let (slots, bitmap) = (pool.slot_count, pool.bitmap_bytes);
        let case = (slot_size, capacity, align);
        assert!(
            bitmap * 8 >= slots,
            "{case:?}: {bitmap} bitmap bytes cannot track {slots} slots"
        );
        assert_eq!(
            bitmap % align,
            0,
            "{case:?}: a {bitmap}-byte bitmap misaligns the slots after it"
        );
        assert!(
            bitmap + slots * slot_size <= capacity,
            "{case:?}: {slots} slots overrun the pool"
        );
        assert!(
            bitmap + (slots + 1) * slot_size > capacity,
            "{case:?}: room for another slot is left over"
        );
    }
}

/// Verify that recycled empty slot pools are reused on the next `try_alloc`
/// without allocating new OS memory, the heap_size should be unchanged.
#[test]
fn recycled_pool_avoids_realloc() {
    let mut allocator = PoolAllocator::default().with_page_size(4096);

    let ptrs: Vec<_> = (0u64..16)
        .map(|i| allocator.try_alloc(i).unwrap().as_ptr())
        .collect();
    assert_eq!(allocator.slot_pools.len(), 1);
    let heap_after_first_alloc = allocator.current_heap_size;

    for ptr in ptrs {
        allocator.free_slot(ptr.cast::<u8>());
    }
    allocator.drop_empty_pools();

    assert_eq!(allocator.slot_pools.len(), 0);
    assert_eq!(allocator.recycled_pools.len(), 1);
    assert_eq!(allocator.current_heap_size, heap_after_first_alloc);

    let heap_before_second_alloc = allocator.current_heap_size;
    for i in 16u64..32 {
        let _ = allocator.try_alloc(i).unwrap();
    }

    assert_eq!(allocator.slot_pools.len(), 1);
    assert_eq!(allocator.recycled_pools.len(), 0);
    assert_eq!(allocator.current_heap_size, heap_before_second_alloc);
}

/// Verify that when more pools become empty than `max_recycled` allows,
/// the overflow is freed to the OS.
#[test]
fn max_recycled_cap_respected() {
    let mut allocator = PoolAllocator::default().with_page_size(32);
    allocator.max_recycled = 0;

    let p1 = allocator.try_alloc(1u64).unwrap().as_ptr();
    let px = allocator.try_alloc(2u64).unwrap().as_ptr();
    let py = allocator.try_alloc(3u64).unwrap().as_ptr();
    assert_eq!(allocator.slot_pools.len(), 1);

    let p2 = allocator.try_alloc(4u64).unwrap().as_ptr();
    assert_eq!(allocator.slot_pools.len(), 2);

    let heap_before = allocator.current_heap_size;

    allocator.free_slot(p1.cast::<u8>());
    allocator.free_slot(px.cast::<u8>());
    allocator.free_slot(py.cast::<u8>());
    allocator.free_slot(p2.cast::<u8>());

    allocator.max_recycled = 1;
    allocator.drop_empty_pools();

    assert_eq!(allocator.slot_pools.len(), 0);
    assert_eq!(allocator.recycled_pools.len(), 1);
    assert!(allocator.current_heap_size < heap_before);
}

/// Objects above 2 KiB get a size class of their own, and a 16 KiB page
/// holds more than one of them.
#[test]
fn size_classes_above_2_kib_allocate() {
    struct LargeObject {
        _data: [u8; 3000],
    }

    let mut allocator = PoolAllocator::default().with_page_size(16384);
    let _a = allocator
        .try_alloc(LargeObject { _data: [0; 3000] })
        .unwrap();
    let _b = allocator
        .try_alloc(LargeObject { _data: [0; 3000] })
        .unwrap();
    assert_eq!(allocator.pools_len(), 1, "both share one page");
}

/// X-3: an object larger than the biggest size class is rejected with an
/// error. It used to `assert!`, i.e. panic from inside an allocator a GC
/// depends on.
#[test]
fn alloc_oversized_object_errors() {
    let mut allocator = PoolAllocator::default().with_page_size(128 * 1024);
    struct OversizedObject {
        _data: [u8; 70000],
    }
    let result = allocator.try_alloc(OversizedObject { _data: [0; 70000] });
    assert!(
        matches!(result, Err(PoolAllocError::ObjectTooLarge { .. })),
        "oversized allocation must error, not panic"
    );
}

/// Every slot satisfies its type's alignment, and no two slots overlap.
/// The 96-byte class is the one whose bitmap is not a multiple of its
/// alignment unless padded.
#[test]
fn slots_respect_type_alignment() {
    #[repr(align(16))]
    struct A16([u64; 12]); // 96 B
    #[repr(align(32))]
    struct A32([u64; 4]);
    #[repr(align(64))]
    struct A64([u64; 8]);
    struct Plain([u64; 3]); // align 8

    let mut a = PoolAllocator::default();
    // Many per class, so bump-advanced slots are covered too.
    let mut handles = Vec::new();
    for i in 0..200u64 {
        let h16 = a.try_alloc(A16([i; 12])).unwrap();
        let h32 = a.try_alloc(A32([i; 4])).unwrap();
        let h64 = a.try_alloc(A64([i; 8])).unwrap();
        let h8 = a.try_alloc(Plain([i; 3])).unwrap();
        let p16 = h16.as_ptr().as_ptr() as usize;
        let p32 = h32.as_ptr().as_ptr() as usize;
        let p64 = h64.as_ptr().as_ptr() as usize;
        let p8 = h8.as_ptr().as_ptr() as usize;
        assert_eq!(p16 % 16, 0, "A16 slot {p16:#x} misaligned at i={i}");
        assert_eq!(p32 % 32, 0, "A32 slot {p32:#x} misaligned at i={i}");
        assert_eq!(p64 % 64, 0, "A64 slot {p64:#x} misaligned at i={i}");
        assert_eq!(p8 % 8, 0, "Plain slot {p8:#x} misaligned at i={i}");
        handles.push((i, h16, h32, h64, h8));
    }
    // Read back once everything is allocated: a slot shared with a later
    // allocation holds that allocation's payload.
    for (i, h16, h32, h64, h8) in handles {
        assert_eq!(h16.as_inner_ref().0, [i; 12], "A16 {i} overwritten");
        assert_eq!(h32.as_inner_ref().0, [i; 4], "A32 {i} overwritten");
        assert_eq!(h64.as_inner_ref().0, [i; 8], "A64 {i} overwritten");
        assert_eq!(h8.as_inner_ref().0, [i; 3], "Plain {i} overwritten");
    }
}

/// X-4: freeing a slot twice is detected instead of corrupting the free
/// list. Pre-fix the node linked to itself and the next two allocations
/// returned the same address.
#[test]
fn double_free_is_detected() {
    let mut a = PoolAllocator::default();
    let ptr = a.try_alloc(42u64).unwrap().as_ptr().cast::<u8>();

    assert!(a.free_slot(ptr), "first free succeeds");
    assert!(!a.free_slot(ptr), "second free must be rejected");

    // The free list is intact: two allocations get two distinct slots.
    let x = a.try_alloc(1u64).unwrap().as_ptr().as_ptr() as usize;
    let y = a.try_alloc(2u64).unwrap().as_ptr().as_ptr() as usize;
    assert_ne!(x, y, "double free must not alias two live allocations");
}
