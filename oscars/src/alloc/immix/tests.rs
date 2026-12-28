use core::ptr::NonNull;

use rust_alloc::vec::Vec;

use super::ImmixHeap;
use rust_alloc::alloc::Layout;

fn addr<T>(ptr: NonNull<T>) -> usize {
    ptr.addr().get()
}

/// The point of Immix: objects of different sizes allocated one after
/// another sit next to each other, in allocation order.
#[test]
fn mixed_sizes_are_allocated_contiguously() {
    let mut heap = ImmixHeap::default();
    let a = addr(heap.try_alloc([1u64; 3]).unwrap());
    let b = addr(heap.try_alloc([2u64; 11]).unwrap());
    let c = addr(heap.try_alloc(3u64).unwrap());
    let d = addr(heap.try_alloc([4u64; 6]).unwrap());
    assert_eq!(b, a + 24);
    assert_eq!(c, b + 88);
    assert_eq!(d, c + 8);
}

#[test]
fn values_survive_and_iteration_sees_every_object() {
    let mut heap = ImmixHeap::default();
    let ptrs: Vec<NonNull<u64>> = (0..5000u64)
        .map(|i| heap.try_alloc(i * 3).unwrap())
        .collect();
    for (i, ptr) in ptrs.iter().enumerate() {
        // SAFETY: allocated above and not freed.
        assert_eq!(unsafe { ptr.read() }, i as u64 * 3);
    }
    assert_eq!(heap.iter_live_slots().count(), 5000);
    assert!(heap.pools_len() > 1, "5000 objects span several blocks");
}

/// A line is reused only once every object on it is gone; the hole is then
/// refilled lowest address first, without touching live neighbours.
#[test]
fn freed_lines_are_reused_without_overlapping_live_objects() {
    let mut heap = ImmixHeap::default();
    // 64-byte objects: two per line.
    let ptrs: Vec<NonNull<[u64; 8]>> = (0..64u64)
        .map(|i| heap.try_alloc([i; 8]).unwrap())
        .collect();
    // Free both objects on lines 4 and 5, and one of the two on line 6.
    for i in [8, 9, 10, 11, 12] {
        assert!(heap.free_slot(ptrs[i].cast()));
    }
    heap.drop_empty_pools();
    let refill: Vec<usize> = (0..4u64)
        .map(|i| addr(heap.try_alloc([100 + i; 8]).unwrap()))
        .collect();
    let expected: Vec<usize> = [8, 9, 10, 11].iter().map(|&i| addr(ptrs[i])).collect();
    assert_eq!(
        refill, expected,
        "lines 4-5 refilled in order; line 6 still holds a live object"
    );
    // SAFETY: never freed.
    assert_eq!(
        unsafe { ptrs[13].read() },
        [13; 8],
        "live neighbour untouched"
    );
}

#[test]
fn object_starts_are_exact() {
    let mut heap = ImmixHeap::default();
    let a = heap.try_alloc([7u64; 4]).unwrap();
    let start = addr(a);
    assert!(heap.is_live_slot_start(start));
    assert!(
        !heap.is_live_slot_start(start + 8),
        "interior pointer rejected"
    );
    assert!(
        !heap.is_live_slot_start(start + 32),
        "unallocated space rejected"
    );
    assert!(heap.free_slot(a.cast()));
    assert!(!heap.is_live_slot_start(start), "freed object rejected");
    assert!(!heap.free_slot(a.cast()), "double free detected");
}

/// A medium object that does not fit the current hole goes to the overflow
/// region; the small objects after it keep filling the hole they were in.
#[test]
fn medium_objects_do_not_skip_small_holes() {
    const BLOCK: usize = super::DEFAULT_BLOCK_SIZE;
    let mut heap = ImmixHeap::default();
    // A fresh block is one hole. Fill all but its last 64 bytes.
    let first = addr(heap.try_alloc([0u64; 8]).unwrap());
    let mut last = first;
    for _ in 1..BLOCK / 64 - 1 {
        last = addr(heap.try_alloc([0u64; 8]).unwrap());
    }
    let medium = addr(heap.try_alloc([0u64; 40]).unwrap());
    let small = addr(heap.try_alloc(0u64).unwrap());
    assert!(
        !(first..first + BLOCK).contains(&medium),
        "a 320-byte object does not fit 64 bytes, so it overflows to another block"
    );
    assert_eq!(small, last + 64, "the small allocator kept its hole");
}

#[test]
fn large_objects_are_allocated_iterated_and_freed() {
    let mut heap = ImmixHeap::default();
    let big = heap.try_alloc([5u8; 20_000]).unwrap();
    let small = heap.try_alloc(1u64).unwrap();
    assert!(heap.is_live_slot_start(addr(big)));
    assert_eq!(heap.iter_live_slots().count(), 2);
    assert!(heap.free_slot(big.cast()));
    assert!(!heap.is_live_slot_start(addr(big)));
    assert!(heap.free_slot(small.cast()));
    heap.drop_empty_pools();
    assert_eq!(heap.pools_len(), 0);
}

#[test]
fn empty_blocks_are_released() {
    let mut heap = ImmixHeap::default().with_page_size(4096);
    let ptrs: Vec<NonNull<u64>> = (0..3000u64).map(|i| heap.try_alloc(i).unwrap()).collect();
    assert!(heap.pools_len() > 4);
    for ptr in ptrs {
        assert!(heap.free_slot(ptr.cast()));
    }
    heap.drop_empty_pools();
    assert_eq!(heap.pools_len(), 0);
    assert_eq!(heap.iter_live_slots().count(), 0);
}

#[test]
fn over_aligned_objects_are_aligned() {
    #[repr(align(64))]
    struct A64(#[allow(dead_code)] u64);
    #[repr(align(256))]
    struct A256(#[allow(dead_code)] u64);

    let mut heap = ImmixHeap::default();
    for _ in 0..50 {
        heap.try_alloc(1u64).unwrap();
        assert_eq!(addr(heap.try_alloc(A64(1)).unwrap()) % 64, 0);
        assert_eq!(addr(heap.try_alloc(A256(1)).unwrap()) % 256, 0);
    }
}

/// Lines are rebuilt from the survivors once per cycle. Over cycles of
/// mixed-size allocation and pseudo-random frees, a new object must never
/// land on a surviving one: every survivor still reads back its own bytes,
/// and stale end bits of freed objects never distort an extent.
#[test]
fn reused_lines_never_overlap_survivors() {
    // Ten cycles of 100 objects span several 4 KiB blocks and refill their
    // holes; every seed tried catches the same breaks as 30 cycles of 300.
    let mut heap = ImmixHeap::default().with_page_size(4096);
    let mut live: Vec<(NonNull<u8>, usize, u8)> = Vec::new();
    let mut state = 0x2545_f491_4f6c_dd1d_u64;
    let mut next = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    // Sizes are multiples of 8 and objects 8-aligned, so whole words are
    // compared: a byte at a time is several times slower under Miri.
    let intact = |live: &[(NonNull<u8>, usize, u8)]| {
        live.iter().all(|&(ptr, size, tag)| {
            let word = u64::from_ne_bytes([tag; 8]);
            // SAFETY: allocated with `size` bytes, 8-aligned, and not yet freed.
            unsafe { core::slice::from_raw_parts(ptr.as_ptr().cast::<u64>(), size / 8) }
                .iter()
                .all(|&w| w == word)
        })
    };
    for cycle in 0..10 {
        for _ in 0..100 {
            // 8 to 320 bytes: small and medium, many spanning lines.
            let size = 8 * (1 + (next() % 40) as usize);
            let tag = (next() % 251) as u8;
            let ptr = heap
                .alloc_layout(Layout::from_size_align(size, 8).unwrap())
                .unwrap();
            // SAFETY: freshly claimed `size` bytes.
            unsafe { ptr.as_ptr().write_bytes(tag, size) };
            live.push((ptr, size, tag));
        }
        assert!(
            intact(&live),
            "cycle {cycle}: an allocation overwrote a survivor"
        );
        live.retain(|&(ptr, _, _)| {
            let keep = next() % 2 == 0;
            if !keep {
                assert!(heap.free_slot(ptr));
            }
            keep
        });
        heap.drop_empty_pools();
    }
    assert_eq!(heap.iter_live_slots().count(), live.len());
}
