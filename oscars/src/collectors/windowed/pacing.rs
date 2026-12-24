//! Byte pacing: how much the mutator may allocate before `windowed` requests
//! its next collection.
//!
//! Allocations are charged the bytes they occupy, header included: the slot
//! size on `mempool3`, the size rounded up to the granule on Immix. The
//! **heap limit** `M` bounds the heap in those bytes: after a
//! collection leaves `L` live bytes, the next is requested once `M - L` more
//! have been charged.
//!
//! With `std`, `M` follows the square-root rule of Kirisame, Shenoy and
//! Panchekha, "Optimal Heap Limits for Reducing Browser Memory Use" (OOPSLA
//! 2022, MemBalancer), equation 2 with the paper's `E_min`:
//!
//! ```text
//! M = L + max(sqrt(L * g / (c * s)), E_min)
//! ```
//!
//! - `g`, the allocation rate: bytes charged per second of mutator time;
//! - `s`, the collection speed: bytes per second of collection time, where
//!   a collection's bytes are the heap it started with (`L` of the previous
//!   collection plus the bytes charged since), all of which it marks or
//!   sweeps;
//! - `c`, the tuning constant, per MiB: `GcConfig::tuning`. Smaller means a
//!   larger heap and fewer collections;
//! - `E_min`: [`MIN_HEADROOM`].
//!
//! The rule and its smoothing live in `collectors/membalancer.rs`. The
//! paper samples `g` once a second on a heartbeat thread; this samples it
//! at each collection, over the mutator time since the previous one. So
//! while a program idles its heap limit stays put, where the paper's
//! falls; the idle time only lowers `g` at the next collection.
//!
//! Without `std` there is no clock, and `M = 2 * L`.
//!
//! Either way `M` is at least [`HEAP_LIMIT_FLOOR`].
//! [`GcContext::set_collect_trigger`](super::GcContext::set_collect_trigger)
//! replaces the rule with a fixed number of bytes per cycle.

use core::cell::Cell;

/// The smallest heap limit, in bytes: below it, a tiny heap would collect
/// after every few allocations. Also the limit before the first collection.
pub(crate) const HEAP_LIMIT_FLOOR: usize = 1 << 20;

/// `E_min`: the least the heap limit exceeds the live bytes by. Keeps a
/// program whose smoothed allocation rate has fallen near zero (it was
/// idle, then wakes) from collecting at once and on every few allocations.
/// The paper uses 2 MB in V8, plus V8's 10 MB nursery; `windowed` has no
/// nursery.
#[cfg(feature = "std")]
pub(crate) const MIN_HEADROOM: usize = 1 << 20;

use crate::collectors::membalancer::{LimitRule, Tuning};
#[cfg(feature = "std")]
use crate::collectors::membalancer::{Pacing, PacingInputs, PacingReport, PacingTotals, Smoothed};

/// `windowed`'s bounds on the heap limit.
const RULE: LimitRule = LimitRule {
    floor: HEAP_LIMIT_FLOOR,
    #[cfg(feature = "std")]
    min_headroom: MIN_HEADROOM,
};

/// Bytes charged since the last collection, against the allowance that
/// requests the next. Shared by a context and its windows.
pub(crate) struct Allowance {
    charged: Cell<usize>,
    limit: Cell<usize>,
}

impl Allowance {
    pub(crate) fn new(limit: usize) -> Self {
        Self {
            charged: Cell::new(0),
            limit: Cell::new(limit),
        }
    }

    /// Charges `bytes`; whether the allowance is used up.
    #[inline(always)]
    pub(crate) fn charge(&self, bytes: usize) -> bool {
        // Cannot overflow: nothing is freed between collections, so every
        // byte charged since the last one is still heap.
        let charged = self.charged.get() + bytes;
        self.charged.set(charged);
        charged >= self.limit.get()
    }

    /// Bytes charged since the last collection.
    #[cfg(any(test, feature = "std"))]
    pub(crate) fn charged(&self) -> usize {
        self.charged.get()
    }

    /// The bytes that may be charged since the last collection before the
    /// next is requested. `usize::MAX` never requests one.
    #[cfg(test)]
    pub(crate) fn limit(&self) -> usize {
        self.limit.get()
    }

    pub(crate) fn set_limit(&self, bytes: usize) {
        self.limit.set(bytes);
    }

    /// Starts a cycle that may charge `limit` bytes.
    pub(crate) fn restart(&self, limit: usize) {
        self.charged.set(0);
        self.limit.set(limit);
    }
}

/// One collection, as the pacer sees it.
pub(crate) struct Cycle {
    /// Bytes charged since the previous collection.
    #[cfg(feature = "std")]
    pub(crate) charged: usize,
    /// Live bytes the collection left.
    pub(crate) live: usize,
    /// Time from the end of the previous collection (or the context's
    /// creation) to the start of this one.
    #[cfg(feature = "std")]
    pub(crate) mutator_nanos: u64,
    #[cfg(feature = "std")]
    pub(crate) collection_nanos: u64,
}

/// Sets the heap limit after each collection.
pub(crate) struct Pacer {
    /// Bytes per cycle fixed by a [`CollectTrigger`](super::CollectTrigger);
    /// the rule is off.
    fixed: Option<usize>,
    /// `L`.
    live: usize,
    /// `M`, as the rule set it.
    limit: usize,
    #[cfg(feature = "std")]
    tuning: Tuning,
    #[cfg(feature = "std")]
    allocation: Smoothed,
    #[cfg(feature = "std")]
    speed: Smoothed,
    #[cfg(feature = "std")]
    totals: PacingTotals,
}

impl Pacer {
    /// A pacer whose rule uses `tuning`, which only `std` reads: without a
    /// clock the limit is twice the live bytes.
    #[cfg_attr(not(feature = "std"), allow(unused_variables))]
    pub(crate) fn new(tuning: Tuning) -> Self {
        Self {
            fixed: None,
            live: 0,
            limit: HEAP_LIMIT_FLOOR,
            #[cfg(feature = "std")]
            tuning,
            #[cfg(feature = "std")]
            allocation: Smoothed::allocation_rate(),
            #[cfg(feature = "std")]
            speed: Smoothed::collection_speed(),
            #[cfg(feature = "std")]
            totals: PacingTotals::default(),
        }
    }

    /// Bytes that may be charged after a collection before the next one is
    /// requested.
    pub(crate) fn allowance(&self) -> usize {
        self.fixed.unwrap_or(self.limit - self.live)
    }

    /// `L`.
    #[cfg(test)]
    pub(crate) fn live(&self) -> usize {
        self.live
    }

    /// Replaces the rule with `bytes` per cycle, or restores it.
    pub(crate) fn set_fixed(&mut self, bytes: Option<usize>) {
        self.fixed = bytes;
    }

    #[cfg(all(test, feature = "std"))]
    pub(crate) fn set_tuning(&mut self, tuning: Tuning) {
        self.tuning = tuning;
    }

    /// Folds `cycle` in and sets the heap limit for the next.
    pub(crate) fn record(&mut self, cycle: &Cycle) {
        #[cfg(feature = "std")]
        {
            let processed = self.live.saturating_add(cycle.charged);
            self.allocation.update(cycle.charged, cycle.mutator_nanos);
            self.speed.update(processed, cycle.collection_nanos);
            let t = &mut self.totals;
            t.collections += 1;
            t.charged_bytes += cycle.charged as u64;
            t.mutator_nanos += cycle.mutator_nanos;
            t.processed_bytes += processed as u64;
            t.collection_nanos += cycle.collection_nanos;
        }
        self.live = cycle.live;
        #[cfg(feature = "std")]
        {
            self.limit = RULE.limit(self.live, &self.allocation, &self.speed, self.tuning);
        }
        #[cfg(not(feature = "std"))]
        {
            self.limit = RULE.proportional_limit(self.live);
        }
    }

    /// `L`, `g` and `s`.
    #[cfg(feature = "std")]
    fn inputs(&self) -> PacingInputs {
        PacingInputs {
            live: self.live,
            allocation_rate: self.allocation.rate(),
            collection_speed: self.speed.rate(),
        }
    }

    /// The rule now, with `charged` bytes charged since the last collection.
    #[cfg(feature = "std")]
    pub(crate) fn snapshot(&self, charged: usize) -> Pacing {
        let inputs = self.inputs();
        Pacing {
            bytes: self.live.saturating_add(charged),
            limit_bytes: self.live.saturating_add(self.allowance()),
            live_bytes: inputs.live,
            allocation_rate: inputs.allocation_rate,
            collection_speed: inputs.collection_speed,
            tuning: self.tuning,
            report: PacingReport::Heap(PacingTotals {
                fixed: self.fixed.is_some(),
                ..self.totals
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(feature = "std")]
    use crate::collectors::membalancer::MIB;

    #[cfg(feature = "std")]
    #[test]
    fn display_is_the_harness_format() {
        use rust_alloc::string::ToString;
        let pacing = Pacing {
            bytes: 1500,
            limit_bytes: 9000,
            live_bytes: 1000,
            allocation_rate: 0.0,
            collection_speed: 0.0,
            tuning: Tuning::DEFAULT,
            report: PacingReport::Heap(PacingTotals {
                collections: 3,
                fixed: false,
                charged_bytes: 6000,
                mutator_nanos: 2_000_000_000,
                processed_bytes: 500,
                collection_nanos: 250_000_000,
            }),
        };
        assert_eq!(
            pacing.to_string(),
            "[gc-pacing] collections=3 final_L_bytes=1000 final_M_bytes=9000 \
             mean_g_bytes_per_s=3000 mean_s_bytes_per_s=2000 c=0.002 fixed=false"
        );
    }

    /// Without `std` the heap limit doubles the live bytes, at least the
    /// floor.
    #[cfg(not(feature = "std"))]
    #[test]
    fn the_proportional_limit_doubles_live_bytes() {
        let mut pacer = Pacer::new(Tuning::DEFAULT);
        assert_eq!(pacer.allowance(), HEAP_LIMIT_FLOOR, "before any collection");
        pacer.record(&Cycle { live: 3 << 20 });
        assert_eq!(pacer.allowance(), 3 << 20);
        pacer.record(&Cycle { live: 100 << 10 });
        assert_eq!(pacer.allowance(), HEAP_LIMIT_FLOOR - (100 << 10));
        pacer.set_fixed(Some(4096));
        pacer.record(&Cycle { live: 3 << 20 });
        assert_eq!(pacer.allowance(), 4096, "a fixed threshold wins");
    }

    #[cfg(feature = "std")]
    const MIB_BYTES: usize = 1 << 20;

    /// A cycle that charged `charged` MiB in `mutator_ms` and collected,
    /// leaving `live` MiB, at `speed` MiB per second of the heap it started
    /// with.
    #[cfg(feature = "std")]
    fn cycle(pacer: &Pacer, charged: usize, mutator_ms: u64, live: usize, speed: u64) -> Cycle {
        let processed = pacer.live / MIB_BYTES + charged;
        Cycle {
            charged: charged * MIB_BYTES,
            live: live * MIB_BYTES,
            mutator_nanos: mutator_ms * 1_000_000,
            collection_nanos: processed as u64 * 1_000_000_000 / speed,
        }
    }

    /// `M - L`, in MiB.
    #[cfg(feature = "std")]
    fn headroom_mib(pacer: &Pacer) -> f64 {
        (pacer.limit - pacer.live) as f64 / MIB
    }

    /// At steady rates the headroom is `sqrt(L g / (c s))`: with `g` 100
    /// MiB/s, `s` 1000 MiB/s and `c` 0.2/MiB, `sqrt(L / 2)` MiB. Four times
    /// the live bytes doubles it.
    #[cfg(feature = "std")]
    #[test]
    fn the_limit_rises_with_the_square_root_of_live_bytes() {
        let mut pacer = Pacer::new(Tuning::new(0.2).unwrap());
        let c = cycle(&pacer, 100, 1000, 64, 1000);
        pacer.record(&c);
        assert!((pacer.allocation.rate() / MIB - 100.0).abs() < 1e-9);
        assert!((pacer.speed.rate() / MIB - 1000.0).abs() < 1e-9);
        let small = headroom_mib(&pacer);
        assert!((small - 32f64.sqrt()).abs() < 2e-6, "{small} MiB");

        let c = cycle(&pacer, 100, 1000, 256, 1000);
        pacer.record(&c);
        let large = headroom_mib(&pacer);
        assert!((large - 128f64.sqrt()).abs() < 2e-6, "{large} MiB");
        assert!((large / small - 2.0).abs() < 1e-6);
        assert_eq!(pacer.allowance(), pacer.limit - pacer.live);

        pacer.set_fixed(Some(4096));
        let c = cycle(&pacer, 100, 1000, 256, 1000);
        pacer.record(&c);
        assert_eq!(pacer.allowance(), 4096, "a fixed threshold wins");
    }

    /// Over a varying sequence `g` and `s` are smoothed as in the paper:
    /// bytes and time separately, keeping 0.95 of the old `g` estimate and
    /// 0.5 of the old `s`, from zero; `s` counts the heap each collection
    /// started with. The limit is equation 2 on the result.
    #[cfg(feature = "std")]
    #[test]
    fn a_sequence_of_cycles_gives_the_formulas_limit() {
        let mut pacer = Pacer::new(Tuning::new(0.5).unwrap());
        // (charged MiB, mutator ms, live MiB, collection ms)
        let cycles = [(30, 100, 20, 15), (90, 600, 50, 40), (10, 400, 40, 70)];
        let mut prev_live = 0.0;
        let (mut gb, mut gt, mut sb, mut st) = (0.0, 0.0, 0.0, 0.0);
        for (charged, mutator_ms, live, collection_ms) in cycles {
            pacer.record(&Cycle {
                charged: charged * MIB_BYTES,
                live: live * MIB_BYTES,
                mutator_nanos: mutator_ms * 1_000_000,
                collection_nanos: collection_ms * 1_000_000,
            });
            let processed = prev_live + charged as f64;
            gb = 0.95 * gb + 0.05 * charged as f64;
            gt = 0.95 * gt + 0.05 * mutator_ms as f64;
            sb = 0.5 * sb + 0.5 * processed;
            st = 0.5 * st + 0.5 * collection_ms as f64;
            prev_live = live as f64;
        }
        // MiB per ms, in both: the ratio is unit-free.
        let (g, s) = (gb / gt, sb / st);
        let p = pacer.snapshot(0);
        assert!((p.allocation_rate / (g * MIB * 1e3) - 1.0).abs() < 1e-12);
        assert!((p.collection_speed / (s * MIB * 1e3) - 1.0).abs() < 1e-12);
        let expected = 40.0 + (40.0 * g / (0.5 * s)).sqrt();
        assert!(
            (headroom_mib(&pacer) + 40.0 - expected).abs() < 2e-6,
            "M = {} MiB, expected {expected}",
            pacer.limit as f64 / MIB
        );
        assert_eq!(p.limit_bytes, pacer.limit);
        assert_eq!(p.live_bytes, 40 * MIB_BYTES);
        assert_eq!(p.report, PacingReport::Heap(pacer.totals));
        assert_eq!(pacer.totals.collections, 3);
        assert_eq!(pacer.totals.charged_bytes, 130 * MIB_BYTES as u64);
        assert_eq!(
            pacer.totals.processed_bytes,
            (30 + 110 + 60) * MIB_BYTES as u64
        );
    }
}
