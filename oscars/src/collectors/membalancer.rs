//! The heap-limit rule both window-scoped collectors pace with: the
//! square-root rule of Kirisame, Shenoy and Panchekha, "Optimal Heap Limits
//! for Reducing Browser Memory Use" (OOPSLA 2022, MemBalancer), equation 2
//! with the paper's `E_min`:
//!
//! ```text
//! M = L + max(sqrt(L * g / (c * s)), E_min)
//! ```
//!
//! `L` is the live bytes after a collection, `g` the rate the heap grows
//! (bytes per second of mutator time), `s` the collection speed (bytes per
//! second of collection time), `c` the [`Tuning`] constant, per MiB. `g` and
//! `s` are smoothed as in the paper's Figure 4: bytes and seconds each
//! through their own moving average, keeping `RATE_SMOOTHING` of the old
//! estimate for `g` and `SPEED_SMOOTHING` for `s`.
//!
//! What `L`, `g` and `s` measure, and the collector's `LimitRule`
//! (`E_min` and the floor), are policy (`windowed/pacing.rs`). Without
//! `std` there is no clock, and the limit is
//! `LimitRule::proportional_limit`.

/// `c`, the tuning constant, per MiB: positive and finite, checked once
/// when built. Smaller means a larger heap and fewer collections.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Tuning(f64);

impl Tuning {
    /// 0.002: on Boa's Octane suite the paper's V8 setting (0.2) collected
    /// far too often; 0.002 kept nearly all the throughput at about half the
    /// peak memory of 0.0002.
    pub const DEFAULT: Self = Self(0.002);

    /// `c`, or `None` unless it is positive and finite.
    #[must_use]
    pub fn new(c: f64) -> Option<Self> {
        (c.is_finite() && c > 0.0).then_some(Self(c))
    }

    /// `c`, per MiB.
    #[must_use]
    pub fn get(self) -> f64 {
        self.0
    }
}

impl Default for Tuning {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Share of the old estimate kept at each sample of `g`, the allocation or
/// promotion rate: the paper's 0.95.
#[cfg(feature = "std")]
const RATE_SMOOTHING: f64 = 0.95;

/// Share of the old estimate kept at each sample of `s`, the collection
/// speed: the paper's 0.5.
#[cfg(feature = "std")]
const SPEED_SMOOTHING: f64 = 0.5;

#[cfg(feature = "std")]
pub(crate) const MIB: f64 = 1_048_576.0;

/// A collector's bounds on equation 2.
#[derive(Clone, Copy, Debug)]
pub(crate) struct LimitRule {
    /// The smallest limit.
    pub(crate) floor: usize,
    /// `E_min`: the least the limit exceeds `L` by.
    #[cfg(feature = "std")]
    pub(crate) min_headroom: usize,
}

impl LimitRule {
    /// Equation 2: `M = L + max(sqrt(L g / (c s)), E_min)`, at least the
    /// floor, with `g` the `allocation` rate and `s` the `collection`
    /// speed.
    ///
    /// A headroom that is not a number -- no rate measured yet, a zero
    /// duration -- falls back to `E_min`.
    #[cfg(feature = "std")]
    pub(crate) fn limit(
        &self,
        live: usize,
        allocation: &Smoothed,
        collection: &Smoothed,
        tuning: Tuning,
    ) -> usize {
        let headroom =
            (live as f64 * MIB * allocation.rate() / (tuning.get() * collection.rate())).sqrt();
        // `as` saturates a finite value past `usize::MAX`.
        let headroom = if headroom.is_finite() {
            headroom as usize
        } else {
            0
        };
        live.saturating_add(headroom.max(self.min_headroom))
            .max(self.floor)
    }

    /// The limit without a clock: `max(2 L, floor)`.
    #[cfg(not(feature = "std"))]
    pub(crate) fn proportional_limit(&self, live: usize) -> usize {
        live.saturating_mul(2).max(self.floor)
    }
}

/// A rate smoothed as the paper does: bytes and nanoseconds each through
/// their own moving average, from zero, so the first sample's rate comes
/// through exactly.
#[cfg(feature = "std")]
#[derive(Clone, Copy)]
pub(crate) struct Smoothed {
    /// Share of the old estimate kept at each sample.
    keep: f64,
    bytes: f64,
    nanos: f64,
}

#[cfg(feature = "std")]
impl Smoothed {
    /// `g`: keeps [`RATE_SMOOTHING`].
    pub(crate) const fn allocation_rate() -> Self {
        Self::keeping(RATE_SMOOTHING)
    }

    /// `s`: keeps [`SPEED_SMOOTHING`].
    pub(crate) const fn collection_speed() -> Self {
        Self::keeping(SPEED_SMOOTHING)
    }

    const fn keeping(keep: f64) -> Self {
        Self {
            keep,
            bytes: 0.0,
            nanos: 0.0,
        }
    }

    /// Keeps `keep` of the estimate and adds `1 - keep` of the sample.
    pub(crate) fn update(&mut self, bytes: usize, nanos: u64) {
        self.bytes = self.keep * self.bytes + (1.0 - self.keep) * bytes as f64;
        self.nanos = self.keep * self.nanos + (1.0 - self.keep) * nanos as f64;
    }

    /// Bytes per second; not a number before any sample.
    pub(crate) fn rate(&self) -> f64 {
        self.bytes / self.nanos * 1e9
    }
}

/// `L`, `g` and `s`, as a pacer last measured them.
#[cfg(feature = "std")]
#[derive(Clone, Copy, Debug)]
pub(crate) struct PacingInputs {
    pub(crate) live: usize,
    pub(crate) allocation_rate: f64,
    pub(crate) collection_speed: f64,
}

/// The heap-limit rule after the last collection, from `GcContext::pacing`:
/// `windowed`'s for the whole heap.
#[cfg(feature = "std")]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Pacing {
    /// The bytes the rule watches now: `windowed`'s heap.
    pub bytes: usize,
    /// `M`: a collection is requested once
    /// `bytes` reaches it. `L` plus the threshold when a
    /// [`CollectTrigger`](super::config::CollectTrigger) fixes one.
    pub limit_bytes: usize,
    /// `L`: live bytes after the last collection.
    pub live_bytes: usize,
    /// `g`: smoothed allocation rate, bytes
    /// per second of mutator time; not a number before the first sample.
    pub allocation_rate: f64,
    /// `s`: smoothed collection speed,
    /// bytes per second; not a number before the first sample.
    pub collection_speed: f64,
    /// `c`.
    pub tuning: Tuning,
    /// Which collector's line `Display` writes.
    pub(crate) report: PacingReport,
}

/// What a [`Pacing`] reports besides the rule.
#[cfg(feature = "std")]
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum PacingReport {
    /// `windowed`'s whole heap, with totals since the context was created.
    #[cfg(feature = "windowed")]
    Heap(PacingTotals),
}

/// `windowed`'s totals since the context was created.
#[cfg(all(feature = "std", feature = "windowed"))]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct PacingTotals {
    pub(crate) collections: u64,
    /// Whether a [`CollectTrigger`](super::config::CollectTrigger)
    /// replaced the rule.
    pub(crate) fixed: bool,
    /// Bytes charged to allocations, up to the last collection.
    pub(crate) charged_bytes: u64,
    /// Mutator time, up to the last collection.
    pub(crate) mutator_nanos: u64,
    /// Bytes the collections started with, summed.
    pub(crate) processed_bytes: u64,
    pub(crate) collection_nanos: u64,
}

/// `windowed`'s `[gc-pacing]` line,
/// with `L` and `M` now and mean `g` and `s` over the context's life.
#[cfg(feature = "std")]
impl core::fmt::Display for Pacing {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self.report {
            #[cfg(feature = "windowed")]
            PacingReport::Heap(t) => write!(
                f,
                "[gc-pacing] collections={} final_L_bytes={} final_M_bytes={} \
                 mean_g_bytes_per_s={:.0} mean_s_bytes_per_s={:.0} c={} fixed={}",
                t.collections,
                self.live_bytes,
                self.limit_bytes,
                t.charged_bytes as f64 / t.mutator_nanos as f64 * 1e9,
                t.processed_bytes as f64 / t.collection_nanos as f64 * 1e9,
                self.tuning.get(),
                t.fixed,
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only a positive, finite `c` is a tuning constant.
    #[test]
    fn tuning_accepts_only_positive_finite_numbers() {
        assert_eq!(Tuning::new(0.5).map(Tuning::get), Some(0.5));
        assert_eq!(
            Tuning::new(f64::MIN_POSITIVE).map(Tuning::get),
            Some(f64::MIN_POSITIVE)
        );
        for bad in [0.0, -0.0, -1.0, f64::INFINITY, f64::NEG_INFINITY, f64::NAN] {
            assert_eq!(Tuning::new(bad), None, "{bad}");
        }
    }

    /// A smaller `c` lets the heap grow further: a quarter of it doubles the
    /// headroom. The headroom never drops below `E_min`, and the limit never
    /// below the floor, including before any rate is known.
    #[cfg(feature = "std")]
    #[test]
    fn tuning_the_minimum_headroom_and_the_floor_bound_the_limit() {
        const MIB_BYTES: usize = 1 << 20;
        let rule = LimitRule {
            floor: 8 * MIB_BYTES,
            min_headroom: 4 * MIB_BYTES,
        };
        let live = 64 * MIB_BYTES;
        let tuning = |c| Tuning::new(c).unwrap();
        // One second of each, so the smoothed rates are the samples.
        let rate = |bytes: f64| {
            let mut rate = Smoothed::allocation_rate();
            rate.update(bytes as usize, 1_000_000_000);
            rate
        };
        let (g, s) = (rate(100.0 * MIB), rate(1000.0 * MIB));
        let headroom = |c| rule.limit(live, &g, &s, tuning(c)) - live;
        // sqrt(64 * 100 / (0.2 * 1000)) = sqrt(32) MiB.
        assert!((headroom(0.2) as f64 / MIB - 32f64.sqrt()).abs() < 1e-6);
        let ratio = headroom(0.05) as f64 / headroom(0.2) as f64;
        assert!((ratio - 2.0).abs() < 1e-6, "{ratio}");
        let limit = |g: &Smoothed, s: &Smoothed| rule.limit(live, g, s, tuning(0.2));
        assert_eq!(limit(&rate(1.0), &s), live + rule.min_headroom);
        let never = Smoothed::allocation_rate();
        assert_eq!(limit(&never, &never), live + rule.min_headroom);
        assert_eq!(limit(&g, &rate(0.0)), live + rule.min_headroom);
        assert_eq!(rule.limit(4096, &g, &s, tuning(0.2)), rule.floor);
    }

    /// The smoothed rate starts at the first sample exactly, then keeps
    /// its share of the bytes and of the time separately.
    #[cfg(feature = "std")]
    #[test]
    fn smoothing_averages_bytes_and_time_separately() {
        let mut rate = Smoothed::keeping(0.75);
        assert!(rate.rate().is_nan());
        rate.update(100, 1_000_000_000);
        assert!((rate.rate() - 100.0).abs() < 1e-9);
        // Bytes 0.75 * 25 + 0.25 * 600 = 168.75 over 0.75 * 0.25 + 0.25 * 1
        // = 0.4375 s. Smoothing the rate gives 225, the share on the sample 500.
        rate.update(600, 1_000_000_000);
        assert!((rate.rate() - 168.75 / 0.4375).abs() < 1e-9);
    }
}
