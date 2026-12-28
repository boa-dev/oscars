//! Pause accounting per kind of collection. Zero without `std`, which has
//! no clock.

pub use crate::collectors::common::PauseStats;

/// Whether a collection may move objects.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    /// Objects stay where they are.
    NonMoving,
    /// Sparse pools may be evacuated and references rewritten.
    Compacting,
}

/// Cumulative pauses, from [`GcContext::gc_stats`](super::GcContext::gc_stats).
#[derive(Clone, Debug, Default)]
pub struct GcStats {
    /// [`collect_at_safepoint`](super::GcContext::collect_at_safepoint) and
    /// [`collect`](super::GcContext::collect): never move.
    pub non_moving: PauseStats,
    /// [`collect_compacting`](super::GcContext::collect_compacting) and
    /// [`collect_at_safepoint_compacting`](super::GcContext::collect_at_safepoint_compacting),
    /// whether or not a pool was sparse enough to evacuate.
    pub compacting: PauseStats,
}

impl GcStats {
    /// Collections of either kind.
    #[must_use]
    pub fn collections(&self) -> u64 {
        self.non_moving.count() + self.compacting.count()
    }

    pub(crate) fn record_pause(&mut self, kind: Kind, nanos: u64) {
        match kind {
            Kind::NonMoving => self.non_moving.record(nanos),
            Kind::Compacting => self.compacting.record(nanos),
        }
    }
}

/// The `[gc-pause]` lines: every
/// collection, then each kind (`kind=` keeps their keys apart). No trailing
/// newline.
impl core::fmt::Display for GcStats {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let mut all = self.non_moving.clone();
        all.merge(&self.compacting);
        writeln!(f, "[gc-pause] {all}")?;
        writeln!(f, "[gc-pause] kind=non_moving {}", self.non_moving)?;
        write!(f, "[gc-pause] kind=compacting {}", self.compacting)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_alloc::string::ToString;

    #[test]
    fn display_is_the_harness_format() {
        let mut stats = GcStats::default();
        stats.record_pause(Kind::NonMoving, 1_500_000);
        stats.record_pause(Kind::Compacting, 2_000_000);
        stats.record_pause(Kind::Compacting, 4_250_000);
        // p50 is 2 ms rounded up to its histogram bucket.
        assert_eq!(
            stats.to_string(),
            "[gc-pause] count=3 total_ms=7.750 max_ms=4.250 p50_ms=2.097 p99_ms=4.250\n\
             [gc-pause] kind=non_moving count=1 total_ms=1.500 max_ms=1.500 p50_ms=1.500 \
             p99_ms=1.500\n\
             [gc-pause] kind=compacting count=2 total_ms=6.250 max_ms=4.250 p50_ms=2.097 \
             p99_ms=4.250"
        );
    }
}
