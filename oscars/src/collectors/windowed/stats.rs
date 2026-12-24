//! Heap diagnostics behind the `heap-stats` feature.
//!
//! Answers two questions before committing to a compacting collector:
//! how much memory a non-moving heap retains beyond what a perfect
//! same-size-class evacuation would need, and which layout would put
//! referents near their referrers.

use core::ptr::NonNull;

use hashbrown::HashMap;

use super::gc::GcBox;
use super::heap::Heap;

/// The OS page; the unit that matters for TLB reach and prefetching.
const OS_PAGE: usize = 4096;

/// Cumulative heap statistics.
///
/// Byte and histogram fields are summed over one snapshot per collection,
/// taken after the sweep, so divide by `collections` for a mean.
#[derive(Default, Clone, Copy, Debug)]
pub struct HeapStats {
    pub collections: u64,
    /// Bytes held by active slot pools.
    pub retained_bytes: u64,
    /// Bytes of live slots (size-class rounding included).
    pub live_bytes: u64,
    /// Bytes a perfect evacuation within each size class would need.
    pub compacted_bytes: u64,
    pub peak_retained_bytes: u64,
    pub peak_live_bytes: u64,
    /// Active pools by `live / slot_count`, in tenths: index 0 is under 10%.
    pub occupancy_deciles: [u64; 10],
    pub locality: EdgeLocality,
    pub generations: Generations,
    pub mark_nanos: u64,
    /// Whole collection, mark included.
    pub total_nanos: u64,
    /// Collections in which compaction found slabs worth evacuating.
    pub compactions: u64,
    /// Objects moved, over all compactions.
    pub evacuated: u64,
    /// Sparse slabs left alone because they held a pinned object.
    pub slabs_kept_by_pins: u64,
}

/// Generational-hypothesis accounting. "Young" means allocated since the
/// previous collection, i.e. what a nursery would hold at a minor GC.
///
/// Survival is judged by full-heap reachability, so it is a lower bound on
/// what a minor GC would retain: it would also keep young objects reachable
/// only from dead old ones.
#[derive(Default, Clone, Copy, Debug)]
pub struct Generations {
    /// Objects allocated since the previous collection.
    pub allocated: u64,
    /// Of those, how many are still reachable: what a minor GC would promote.
    pub young_survivors: u64,
    /// Heap edges from an old object to a young one: what a write barrier
    /// would have had to record.
    pub old_to_young_edges: u64,
    /// Distinct old objects holding such an edge: remembered-set entries.
    pub remembered_objects: u64,
    /// Root references (root table or embedder roots) to young objects:
    /// slots a copying nursery would have to rewrite outside the heap.
    pub root_to_young_edges: u64,
}

/// Where heap edges land, counted for every edge traced from a heap object.
///
/// The `same_os_page*` fields count edges whose source and target share a
/// 4 KiB page under four layouts: the real one, and three hypothetical ones a
/// different allocator or an evacuating collector would produce.
#[derive(Default, Clone, Copy, Debug)]
pub struct EdgeLocality {
    pub edges: u64,
    /// Source and target in the same slot pool.
    pub same_pool: u64,
    /// Source and target in different size classes. No evacuation that
    /// preserves size classes can make these adjacent.
    pub cross_class: u64,
    /// As currently laid out: size-segregated pools.
    pub same_os_page: u64,
    /// Size-segregated, each class evacuated contiguously in discovery order.
    pub same_os_page_mark_order: u64,
    /// One mixed-size region, evacuated in discovery order (a copying or
    /// Immix-style evacuating collector).
    pub same_os_page_mixed_mark_order: u64,
    /// One mixed-size region in allocation order (a bump allocator). Ignores
    /// hole reuse, so it flatters long-lived objects.
    pub same_os_page_alloc_order: u64,
}

/// Allocation-order byte offsets, as a single bump region would assign them.
#[derive(Default)]
pub(crate) struct AllocOrder {
    next: usize,
    offsets: HashMap<usize, usize>,
}

impl AllocOrder {
    pub(crate) fn record(&mut self, ptr: NonNull<u8>, size: usize) {
        self.offsets.insert(ptr.addr().get(), self.next);
        self.next += size.next_multiple_of(8);
    }

    pub(crate) fn forget(&mut self, ptr: NonNull<u8>) {
        self.offsets.remove(&ptr.addr().get());
    }

    /// Carries an evacuated object's allocation-order offset to its new
    /// address.
    pub(crate) fn moved(&mut self, from: NonNull<u8>, to: NonNull<u8>) {
        if let Some(offset) = self.offsets.remove(&from.addr().get()) {
            self.offsets.insert(to.addr().get(), offset);
        }
    }

    fn same_page(&self, a: NonNull<u8>, b: NonNull<u8>) -> bool {
        match (
            self.offsets.get(&a.addr().get()),
            self.offsets.get(&b.addr().get()),
        ) {
            (Some(x), Some(y)) => x / OS_PAGE == y / OS_PAGE,
            _ => false,
        }
    }
}

/// Mark-time edge classification, owned by the mark sink for one cycle.
pub(crate) struct LocalityProbe {
    /// The object being traced; `None` while tracing roots.
    pub(crate) current: Option<NonNull<u8>>,
    pub(crate) counts: EdgeLocality,
    pub(crate) generations: Generations,
    /// Allocation ids at or above this are young.
    young_boundary: u64,
    /// Last old object counted into `remembered_objects`.
    remembered_src: Option<NonNull<u8>>,
    /// Borrowed from the context for the mark phase.
    alloc_order: *const AllocOrder,
    /// Address -> (offset within its class, offset in one mixed region),
    /// both assigned at discovery.
    discovered: HashMap<usize, (usize, usize)>,
    next_in_class: HashMap<usize, usize>,
    next_mixed: usize,
}

/// Allocation id of a live object.
fn alloc_id_of(ptr: NonNull<u8>) -> u64 {
    // SAFETY: only called on live objects, whose header is initialised.
    unsafe { (*ptr.cast::<GcBox<()>>().as_ptr()).header.alloc_id.raw() }
}

impl LocalityProbe {
    pub(crate) fn new(alloc_order: *const AllocOrder, young_boundary: u64) -> Self {
        Self {
            current: None,
            counts: EdgeLocality::default(),
            generations: Generations::default(),
            young_boundary,
            remembered_src: None,
            alloc_order,
            discovered: HashMap::new(),
            next_in_class: HashMap::new(),
            next_mixed: 0,
        }
    }

    /// Records one edge to `dst`. `newly_marked` says whether this edge
    /// discovered it, which is where an evacuating marker would copy it.
    pub(crate) fn record(&mut self, heap: &Heap, dst: NonNull<u8>, newly_marked: bool) {
        let Some((dst_pool, dst_class)) = heap.locate(dst) else {
            return;
        };
        if newly_marked {
            let in_class = self.next_in_class.entry(dst_class).or_insert(0);
            self.discovered
                .insert(dst.addr().get(), (*in_class, self.next_mixed));
            *in_class += dst_class;
            self.next_mixed += dst_class;
        }
        let dst_young = alloc_id_of(dst) >= self.young_boundary;
        if newly_marked && dst_young {
            self.generations.young_survivors += 1;
        }
        let Some(src) = self.current else {
            if dst_young {
                self.generations.root_to_young_edges += 1;
            }
            return;
        };
        let Some((src_pool, src_class)) = heap.locate(src) else {
            return;
        };
        if dst_young && alloc_id_of(src) < self.young_boundary {
            let g = &mut self.generations;
            g.old_to_young_edges += 1;
            if self.remembered_src != Some(src) {
                g.remembered_objects += 1;
                self.remembered_src = Some(src);
            }
        }
        let c = &mut self.counts;
        c.edges += 1;
        if src_pool == dst_pool {
            c.same_pool += 1;
        }
        if src.addr().get() / OS_PAGE == dst.addr().get() / OS_PAGE {
            c.same_os_page += 1;
        }
        // SAFETY: the context keeps the table borrowed for the mark phase.
        if unsafe { &*self.alloc_order }.same_page(src, dst) {
            c.same_os_page_alloc_order += 1;
        }
        if src_class != dst_class {
            c.cross_class += 1;
        }
        let (Some(&(src_in_class, src_mixed)), Some(&(dst_in_class, dst_mixed))) = (
            self.discovered.get(&src.addr().get()),
            self.discovered.get(&dst.addr().get()),
        ) else {
            return;
        };
        if src_mixed / OS_PAGE == dst_mixed / OS_PAGE {
            c.same_os_page_mixed_mark_order += 1;
        }
        if src_class == dst_class && src_in_class / OS_PAGE == dst_in_class / OS_PAGE {
            c.same_os_page_mark_order += 1;
        }
    }
}

impl HeapStats {
    /// Folds one post-sweep snapshot and one cycle's mark data in.
    pub(crate) fn record_cycle(
        &mut self,
        heap: &Heap,
        locality: &EdgeLocality,
        generations: &Generations,
        compaction: Option<&super::compact::CompactionReport>,
        mark_nanos: u64,
        total_nanos: u64,
    ) {
        // Per size class: (live slots, slots per pool, bytes per pool).
        let mut classes: HashMap<usize, (usize, usize, usize)> = HashMap::new();
        let (mut retained, mut live) = (0u64, 0u64);
        for pool in heap.pool_occupancy() {
            retained += pool.bytes as u64;
            live += (pool.live * pool.slot_size) as u64;
            let decile = (pool.live * 10 / pool.slot_count.max(1)).min(9);
            self.occupancy_deciles[decile] += 1;
            let class = classes.entry(pool.slot_size).or_insert((0, 0, 0));
            class.0 += pool.live;
            if pool.slot_count > class.1 {
                class.1 = pool.slot_count;
                class.2 = pool.bytes;
            }
        }
        let compacted: usize = classes
            .values()
            .map(|&(live, per_pool, bytes)| live.div_ceil(per_pool.max(1)) * bytes)
            .sum();

        self.collections += 1;
        self.retained_bytes += retained;
        self.live_bytes += live;
        self.compacted_bytes += compacted as u64;
        self.peak_retained_bytes = self.peak_retained_bytes.max(retained);
        self.peak_live_bytes = self.peak_live_bytes.max(live);
        let l = &mut self.locality;
        l.edges += locality.edges;
        l.same_pool += locality.same_pool;
        l.cross_class += locality.cross_class;
        l.same_os_page += locality.same_os_page;
        l.same_os_page_mark_order += locality.same_os_page_mark_order;
        l.same_os_page_mixed_mark_order += locality.same_os_page_mixed_mark_order;
        l.same_os_page_alloc_order += locality.same_os_page_alloc_order;
        self.mark_nanos += mark_nanos;
        self.total_nanos += total_nanos;
        let g = &mut self.generations;
        g.allocated += generations.allocated;
        g.young_survivors += generations.young_survivors;
        g.old_to_young_edges += generations.old_to_young_edges;
        g.remembered_objects += generations.remembered_objects;
        g.root_to_young_edges += generations.root_to_young_edges;
        if let Some(c) = compaction {
            self.compactions += 1;
            self.evacuated += c.moved as u64;
            self.slabs_kept_by_pins += c.kept_by_pins as u64;
        }
    }
}
