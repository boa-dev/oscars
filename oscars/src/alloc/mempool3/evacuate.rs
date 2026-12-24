//! Evacuation: emptying sparse pools by copying their live slots into other
//! pools of the same size class.
//!
//! The allocator only moves bytes and records where they went. Rewriting the
//! references to a moved slot is the caller's job (a collector's fixup pass),
//! which is why a cycle is split into plan, move, look up, finish.

use core::ptr::NonNull;

use rust_alloc::vec::Vec;

use super::{PoolAllocError, PoolAllocator, SIZE_CLASSES};

/// One evacuation cycle: which pools are being emptied, and where each of
/// their moved slots went.
///
/// Pool indices stay valid for the whole cycle because pools are only
/// appended until [`PoolAllocator::finish_evacuation`] and the following
/// `drop_empty_pools`.
pub struct Evacuation {
    /// Indexed by pool index at planning time: `true` for a source pool.
    is_source: Vec<bool>,
    /// Source pools sorted by slot base, for address lookup.
    sources: Vec<Source>,
    /// Per size class, the pool the last slot was copied into.
    target: [usize; SIZE_CLASSES.len()],
    /// Sparse pools left out because they hold a slot that cannot move.
    kept_unmovable: usize,
}

struct Source {
    pool: usize,
    base: usize,
    end: usize,
    slot_size: usize,
    /// Indexed by slot: the slot's new address, once moved.
    forward: Vec<Option<NonNull<u8>>>,
}

impl Evacuation {
    fn source_index(&self, addr: usize) -> Option<usize> {
        let i = self
            .sources
            .partition_point(|s| s.base <= addr)
            .checked_sub(1)?;
        (addr < self.sources[i].end).then_some(i)
    }

    /// The new address of the slot that was at `ptr`, if it was moved.
    #[must_use]
    pub fn forward(&self, ptr: NonNull<u8>) -> Option<NonNull<u8>> {
        let addr = ptr.addr().get();
        let source = &self.sources[self.source_index(addr)?];
        source.forward[(addr - source.base) / source.slot_size]
    }

    /// Number of source pools.
    #[must_use]
    pub fn source_count(&self) -> usize {
        self.sources.len()
    }

    /// Sparse pools left out because they hold a slot that cannot move.
    #[must_use]
    pub fn kept_unmovable(&self) -> usize {
        self.kept_unmovable
    }

    /// Old addresses of every slot that was moved.
    pub fn moved_sources(&self) -> impl Iterator<Item = NonNull<u8>> + '_ {
        self.sources.iter().flat_map(|s| {
            s.forward.iter().enumerate().filter_map(move |(i, moved)| {
                moved.and_then(|_| NonNull::new((s.base + i * s.slot_size) as *mut u8))
            })
        })
    }
}

impl PoolAllocator<'_> {
    /// Picks the pools worth emptying.
    ///
    /// Within each size class, a pool is a candidate if it is at most
    /// `max_live_percent` full and every live slot in it satisfies
    /// `movable`: a pool holding even one slot that cannot move will not
    /// empty, so moving the rest out would only duplicate them. The class is
    /// evacuated only if moving the candidates' live slots would free at
    /// least one whole pool. Returns `None` when no class qualifies.
    #[must_use]
    pub fn plan_evacuation(
        &self,
        max_live_percent: usize,
        movable: impl Fn(NonNull<u8>) -> bool,
    ) -> Option<Evacuation> {
        let mut is_source = rust_alloc::vec![false; self.slot_pools.len()];
        let mut sources = Vec::new();
        let mut kept_unmovable = 0;
        for &slot_size in SIZE_CLASSES {
            let candidates: Vec<usize> = (0..self.slot_pools.len())
                .filter(|&i| {
                    let pool = &self.slot_pools[i];
                    if pool.slot_size != slot_size
                        || pool.live.get() * 100 > pool.slot_count * max_live_percent
                    {
                        return false;
                    }
                    let all_movable = pool.iter_live().all(&movable);
                    kept_unmovable += usize::from(!all_movable);
                    all_movable
                })
                .collect();
            let live: usize = candidates
                .iter()
                .map(|&i| self.slot_pools[i].live.get())
                .sum();
            let per_pool = candidates
                .iter()
                .map(|&i| self.slot_pools[i].slot_count)
                .max()
                .unwrap_or(1);
            if candidates.len() <= live.div_ceil(per_pool) {
                continue;
            }
            for i in candidates {
                let pool = &self.slot_pools[i];
                let (base, end) = pool.slot_range();
                is_source[i] = true;
                sources.push(Source {
                    pool: i,
                    base,
                    end,
                    slot_size: pool.slot_size,
                    forward: rust_alloc::vec![None; pool.slot_count],
                });
            }
        }
        if sources.is_empty() {
            return None;
        }
        sources.sort_unstable_by_key(|s| s.base);
        Some(Evacuation {
            is_source,
            sources,
            target: [usize::MAX; SIZE_CLASSES.len()],
            kept_unmovable,
        })
    }

    /// Live slots of every source pool, the candidates for
    /// [`evacuate`](Self::evacuate).
    pub fn evacuation_sources<'a>(
        &'a self,
        evacuation: &'a Evacuation,
    ) -> impl Iterator<Item = NonNull<u8>> + 'a {
        evacuation
            .sources
            .iter()
            .flat_map(|s| self.slot_pools[s.pool].iter_live())
    }

    /// Copies the slot at `ptr`, which must be a live slot of a source pool,
    /// into a pool of the same size class that is not a source, and records
    /// the move. The source slot stays allocated until
    /// [`finish_evacuation`](Self::finish_evacuation).
    ///
    /// # Errors
    /// [`PoolAllocError`] if no target slot can be allocated.
    ///
    /// # Panics
    /// If `ptr` is not in a source pool.
    pub fn evacuate(
        &mut self,
        evacuation: &mut Evacuation,
        ptr: NonNull<u8>,
    ) -> Result<NonNull<u8>, PoolAllocError> {
        let addr = ptr.addr().get();
        let s = evacuation
            .source_index(addr)
            .unwrap_or_else(|| panic!("evacuate: {ptr:p} is not in a source pool"));
        let source = &evacuation.sources[s];
        let slot_size = source.slot_size;
        let align = self.slot_pools[source.pool].align;
        let sc_idx = SIZE_CLASSES
            .iter()
            .position(|&size| size == slot_size)
            .expect("pool slot sizes are size classes");

        let cached_slot = self
            .slot_pools
            .get(evacuation.target[sc_idx])
            .filter(|pool| pool.align >= align)
            .and_then(|pool| pool.alloc_slot());
        let new = match cached_slot {
            Some(slot) => slot,
            None => {
                let (pool, slot) = self.alloc_slot_slow(sc_idx, align, &evacuation.is_source)?;
                evacuation.target[sc_idx] = pool;
                slot
            }
        };
        // SAFETY: both are distinct slots of `slot_size` bytes, the source
        // live and the target freshly claimed. The copy is untyped, so
        // padding and uninitialised bytes are carried over as they are.
        unsafe { core::ptr::copy_nonoverlapping(ptr.as_ptr(), new.as_ptr(), slot_size) };
        let source = &mut evacuation.sources[s];
        source.forward[(addr - source.base) / slot_size] = Some(new);
        Ok(new)
    }

    /// Frees every source slot that was moved, without running drop glue:
    /// its bytes now live at the new address. Follow with
    /// `drop_empty_pools` to release the pools that emptied.
    pub fn finish_evacuation(&mut self, evacuation: &Evacuation) {
        for source in &evacuation.sources {
            let pool = &self.slot_pools[source.pool];
            for (i, moved) in source.forward.iter().enumerate() {
                if moved.is_some() {
                    pool.free_slot(pool.slot_ptr(i));
                }
            }
        }
    }
}
