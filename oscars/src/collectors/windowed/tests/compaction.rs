// `windowed`-only tests that need a moving heap.

use super::*;

/// Compaction moves the leaves the values of live keys point at, and each
/// value follows its leaf. The values of the dead keys among them are gone.
#[test]
fn compaction_moves_what_a_live_keys_value_points_at() {
    take_watched();
    // Freed slots must be reused, or no pool is sparse enough to evacuate.
    let mut ctx = GcContext::with_config(GcConfig {
        page_size: SMALL_PAGE,
        verify_heap: true,
        poison: Poison::Off,
        ..test_config()
    });
    let (live, dead, before) = ctx.mutate(|mc| {
        let (mut live, mut dead, mut before) = (Vec::new(), Vec::new(), Vec::new());
        for i in 0..64u32 {
            let key = mc.alloc(Leaf(i));
            let eph = watched_ephemeron(&mc, key, i + 1_000_000);
            // Garbage of the leaves' size, so their pools are sparse.
            for _ in 0..4 {
                let _ = mc.alloc(Leaf(0));
            }
            if i % 2 == 0 {
                let gc = eph.fetch(&mc);
                before.push(addr_of(gc.value(&mc).expect("key alive").leaf));
                live.push((eph, mc.root_persistent::<LeafFamily>(key)));
            } else {
                dead.push(eph);
            }
        }
        (live, dead, before)
    });
    ctx.collect_compacting();
    let log = take_watched();
    let finalized = log.iter().filter(|(e, _)| *e == "finalize").count();
    assert_eq!((finalized, log.len()), (dead.len(), 2 * dead.len()));
    ctx.mutate(|mc| {
        let mut moved = 0;
        for ((eph, key), before) in live.iter().zip(&before) {
            let (gc, key) = (eph.fetch(&mc), key.fetch(&mc));
            let value = gc.value(&mc).expect("key alive");
            assert_eq!(value.leaf.0, key.0 + 1_000_000, "value rewritten");
            moved += usize::from(addr_of(value.leaf) != *before);
        }
        assert!(moved > 0, "fixture should force value leaves to move");
        for eph in &dead {
            assert!(eph.fetch(&mc).value(&mc).is_none());
        }
    });
}
