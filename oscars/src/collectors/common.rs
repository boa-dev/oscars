//! Common types shared across all mark-and-sweep collector implementations.

use core::any::TypeId;
use core::cell::{Cell, OnceCell};
use core::marker::PhantomData;
use core::num::{
    NonZeroI8, NonZeroI16, NonZeroI32, NonZeroI64, NonZeroI128, NonZeroIsize, NonZeroU8,
    NonZeroU16, NonZeroU32, NonZeroU64, NonZeroU128, NonZeroUsize,
};
use core::sync::atomic;

use rust_alloc::borrow::{Cow, ToOwned};
use rust_alloc::boxed::Box;
use rust_alloc::collections::{BTreeMap, BTreeSet, BinaryHeap, LinkedList, VecDeque};
use rust_alloc::rc::Rc;
use rust_alloc::string::String;
use rust_alloc::vec::Vec;

#[cfg(feature = "std")]
use std::collections::{HashMap, HashSet};

/// Substitute for the [`Drop`] trait for garbage collected types
///
/// Implement this to run cleanup logic before the GC frees an object.
/// The default implementation is a no-op
pub trait Finalize {
    /// Whether this type's own [`finalize`](Self::finalize) may do
    /// anything. `false` promises it is the empty default, which lets a
    /// collector skip finalizing a dead object whose type and fields all
    /// say so (see each collector's `Trace::needs_finalize`).
    ///
    /// Defaults to `true`, the conservative answer for a hand-written impl.
    /// `#[derive(Finalize)]` and every sized impl in this module return `false`.
    ///
    /// A function rather than an associated const, and `Self: Sized`, so
    /// that the trait stays dyn-compatible: `mark_sweep` uses `dyn Trace`
    /// with `Finalize` as a supertrait.
    #[inline]
    fn custom() -> bool
    where
        Self: Sized,
    {
        true
    }

    /// Cleanup logic for a type
    fn finalize(&self) {}
}

// primitive and standard library blanket impls

macro_rules! simple_finalize {
    ($($T:ty),* $(,)?) => {
        $( impl Finalize for $T { fn custom() -> bool { false } } )*
    }
}

simple_finalize![
    (),
    bool,
    isize,
    usize,
    i8,
    u8,
    i16,
    u16,
    i32,
    u32,
    i64,
    u64,
    i128,
    u128,
    f32,
    f64,
    char,
    TypeId,
    String,
    Rc<str>,
    NonZeroIsize,
    NonZeroUsize,
    NonZeroI8,
    NonZeroU8,
    NonZeroI16,
    NonZeroU16,
    NonZeroI32,
    NonZeroU32,
    NonZeroI64,
    NonZeroU64,
    NonZeroI128,
    NonZeroU128,
];

#[cfg(target_has_atomic = "8")]
simple_finalize![atomic::AtomicBool, atomic::AtomicI8, atomic::AtomicU8];

#[cfg(target_has_atomic = "16")]
simple_finalize![atomic::AtomicI16, atomic::AtomicU16];

#[cfg(target_has_atomic = "32")]
simple_finalize![atomic::AtomicI32, atomic::AtomicU32];

#[cfg(target_has_atomic = "64")]
simple_finalize![atomic::AtomicI64, atomic::AtomicU64];

#[cfg(target_has_atomic = "ptr")]
simple_finalize![atomic::AtomicIsize, atomic::AtomicUsize];

impl<T: ?Sized> Finalize for &'static T {
    fn custom() -> bool {
        false
    }
}

impl<T: Finalize, const N: usize> Finalize for [T; N] {
    fn custom() -> bool {
        false
    }
}

// Function pointer tuples, provide `Finalize` for function types.
macro_rules! fn_finalize_one {
    ($ty:ty $(,$args:ident)*) => {
        impl<Ret $(,$args)*> Finalize for $ty { fn custom() -> bool { false } }
    }
}
macro_rules! fn_finalize_group {
    () => {
        fn_finalize_one!(extern "Rust" fn () -> Ret);
        fn_finalize_one!(extern "C"    fn () -> Ret);
        fn_finalize_one!(unsafe extern "Rust" fn () -> Ret);
        fn_finalize_one!(unsafe extern "C"    fn () -> Ret);
    };
    ($($args:ident),*) => {
        fn_finalize_one!(extern "Rust" fn ($($args),*) -> Ret, $($args),*);
        fn_finalize_one!(extern "C"    fn ($($args),*) -> Ret, $($args),*);
        fn_finalize_one!(extern "C"    fn ($($args),*, ...) -> Ret, $($args),*);
        fn_finalize_one!(unsafe extern "Rust" fn ($($args),*) -> Ret, $($args),*);
        fn_finalize_one!(unsafe extern "C"    fn ($($args),*) -> Ret, $($args),*);
        fn_finalize_one!(unsafe extern "C"    fn ($($args),*, ...) -> Ret, $($args),*);
    }
}

macro_rules! tuple_finalize {
    () => {};
    ($($args:ident),*) => {
        impl<$($args),*> Finalize for ($($args,)*) { fn custom() -> bool { false } }
    }
}

macro_rules! type_arg_impls {
    ($(($($args:ident),*);)*) => {
        $(
            fn_finalize_group!($($args),*);
            tuple_finalize!($($args),*);
        )*
    }
}

type_arg_impls![
    ();
    (A);
    (A, B);
    (A, B, C);
    (A, B, C, D);
    (A, B, C, D, E);
    (A, B, C, D, E, F);
    (A, B, C, D, E, F, G);
    (A, B, C, D, E, F, G, H);
    (A, B, C, D, E, F, G, H, I);
    (A, B, C, D, E, F, G, H, I, J);
    (A, B, C, D, E, F, G, H, I, J, K);
    (A, B, C, D, E, F, G, H, I, J, K, L);
];

/// `impl Finalize` with an empty `finalize`, for types defined elsewhere.
macro_rules! empty_finalize {
    ($(#[$meta:meta])* [$($generics:tt)*] $t:ty $(where $($bounds:tt)+)?) => {
        $(#[$meta])*
        impl<$($generics)*> Finalize for $t $(where $($bounds)+)? {
            fn custom() -> bool {
                false
            }
        }
    };
}

empty_finalize!([T: Finalize + ?Sized] Box<T>);
empty_finalize!([T: Finalize] Box<[T]>);
empty_finalize!([T: Finalize] Vec<T>);
empty_finalize!(#[cfg(feature = "thin-vec")] [T: Finalize] thin_vec::ThinVec<T>);
empty_finalize!([T: Finalize] Option<T>);
empty_finalize!([T: Finalize, E: Finalize] Result<T, E>);
empty_finalize!([T: Ord + Finalize] BinaryHeap<T>);
empty_finalize!([K: Finalize, V: Finalize] BTreeMap<K, V>);
empty_finalize!([T: Finalize] BTreeSet<T>);
empty_finalize!([T: Finalize] LinkedList<T>);
empty_finalize!([T: Finalize] VecDeque<T>);

use core::hash::{BuildHasher, Hash};
empty_finalize!(
    [K: Eq + Hash + Finalize, V: Finalize, S: BuildHasher] hashbrown::hash_map::HashMap<K, V, S>
);
empty_finalize!(#[cfg(feature = "std")] [K: Eq + Hash + Finalize, V: Finalize, S: BuildHasher] HashMap<K, V, S>);
empty_finalize!(#[cfg(feature = "std")] [T: Eq + Hash + Finalize, S: BuildHasher] HashSet<T, S>);

empty_finalize!([T: Finalize] Cell<Option<T>>);
empty_finalize!([T: Finalize] OnceCell<T>);
empty_finalize!([T: ToOwned + Finalize + ?Sized] Cow<'static, T> where T::Owned: Finalize);

empty_finalize!([T] PhantomData<T>);

empty_finalize!(#[cfg(feature = "icu")] [] icu_locale_core::LanguageIdentifier);
empty_finalize!(#[cfg(feature = "icu")] [] icu_locale_core::Locale);
empty_finalize!(#[cfg(feature = "either")] [L: Finalize, R: Finalize] either::Either<L, R>);
empty_finalize!(#[cfg(feature = "arrayvec")] [T: Finalize, const N: usize] arrayvec::ArrayVec<T, N>);

// Unsized: `custom` requires `Self: Sized`, so these keep the default; it
// can never be asked of them.
impl Finalize for str {}
#[cfg(feature = "std")]
impl Finalize for std::path::Path {}

empty_finalize!(#[cfg(feature = "std")] [] std::path::PathBuf);
empty_finalize!(#[cfg(feature = "std")] [] std::time::Instant);
empty_finalize!(#[cfg(feature = "std")] [] std::time::SystemTime);

#[cfg(feature = "windowed")]
pub use pauses::PauseStats;
#[cfg(feature = "windowed")]
pub(crate) use pauses::{MutatorClock, Timer};

/// Collection timing for `windowed`. Without `std` there is no clock, so
/// every reading is zero.
#[cfg(feature = "windowed")]
mod pauses {
    #[cfg(feature = "std")]
    use core::cell::Cell;
    // `std::time::Instant::now` panics on `wasm32-unknown-unknown`, which has
    // no clock; `web_time` reads `performance.now()` there instead.
    #[cfg(all(
        feature = "std",
        not(all(target_family = "wasm", target_os = "unknown"))
    ))]
    use std::time::Instant;
    #[cfg(all(feature = "std", target_family = "wasm", target_os = "unknown"))]
    use web_time::Instant;

    /// Pause histogram buckets: exact below 8 ns, then 8 log-linear buckets
    /// per power of two, so a percentile is off by at most 1/8 of its value.
    const SUB_BUCKETS: u32 = 8;
    const BUCKETS: usize = (SUB_BUCKETS as usize) * 62;

    /// Histogram bucket of a pause of `nanos`.
    fn bucket_of(nanos: u64) -> usize {
        if nanos < u64::from(SUB_BUCKETS) {
            return nanos as usize;
        }
        let exp = 63 - nanos.leading_zeros(); // >= 3
        let sub = (nanos >> (exp - 3)) & u64::from(SUB_BUCKETS - 1);
        (SUB_BUCKETS * (exp - 2)) as usize + sub as usize
    }

    /// Smallest pause that falls in `bucket`, for `bucket < BUCKETS`.
    fn bucket_floor(bucket: usize) -> u64 {
        let sub_buckets = SUB_BUCKETS as usize;
        if bucket < sub_buckets {
            return bucket as u64;
        }
        let exp = (bucket / sub_buckets + 2) as u32;
        let sub = (bucket % sub_buckets) as u64;
        (u64::from(SUB_BUCKETS) + sub) << (exp - 3)
    }

    /// Pauses of one kind of collection. Fixed size however many collections
    /// run: percentiles come from a log-linear histogram.
    #[derive(Clone, Debug)]
    pub struct PauseStats {
        count: u64,
        total_nanos: u64,
        max_nanos: u64,
        histogram: [u64; BUCKETS],
    }

    impl Default for PauseStats {
        fn default() -> Self {
            Self {
                count: 0,
                total_nanos: 0,
                max_nanos: 0,
                histogram: [0; BUCKETS],
            }
        }
    }

    impl PauseStats {
        pub(crate) fn record(&mut self, nanos: u64) {
            self.count += 1;
            self.total_nanos += nanos;
            self.max_nanos = self.max_nanos.max(nanos);
            self.histogram[bucket_of(nanos)] += 1;
        }

        /// Collections of this kind.
        #[must_use]
        pub fn count(&self) -> u64 {
            self.count
        }

        /// Sum of their pauses.
        #[must_use]
        pub fn total_nanos(&self) -> u64 {
            self.total_nanos
        }

        /// Longest pause.
        #[must_use]
        pub fn max_nanos(&self) -> u64 {
            self.max_nanos
        }

        /// The `percent`-th percentile pause (nearest rank), or 0 with no
        /// samples. Rounded up to its histogram bucket's upper end, so at most
        /// 1/8 above the true value, and never above [`max_nanos`](Self::max_nanos).
        #[must_use]
        pub fn percentile(&self, percent: u32) -> u64 {
            if self.count == 0 {
                return 0;
            }
            let rank = (self.count * u64::from(percent.min(100)))
                .div_ceil(100)
                .max(1);
            let mut seen = 0;
            for (bucket, &n) in self.histogram.iter().enumerate() {
                seen += n;
                if seen >= rank {
                    let ceiling = if bucket + 1 < BUCKETS {
                        bucket_floor(bucket + 1) - 1
                    } else {
                        u64::MAX
                    };
                    return ceiling.min(self.max_nanos);
                }
            }
            self.max_nanos
        }

        #[must_use]
        pub fn p50(&self) -> u64 {
            self.percentile(50)
        }

        #[must_use]
        pub fn p99(&self) -> u64 {
            self.percentile(99)
        }

        /// Adds `other`'s pauses to these.
        #[cfg_attr(not(feature = "windowed"), allow(dead_code))]
        pub(crate) fn merge(&mut self, other: &Self) {
            self.count += other.count;
            self.total_nanos += other.total_nanos;
            self.max_nanos = self.max_nanos.max(other.max_nanos);
            for (mine, theirs) in self.histogram.iter_mut().zip(&other.histogram) {
                *mine += theirs;
            }
        }
    }

    /// `count=.. total_ms=.. max_ms=.. p50_ms=.. p99_ms=..`, the fields of
    /// the `[gc-pause]` and `[gc-kind]` lines.
    impl core::fmt::Display for PauseStats {
        fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            let ms = |nanos: u64| nanos as f64 / 1e6;
            write!(
                f,
                "count={} total_ms={:.3} max_ms={:.3} p50_ms={:.3} p99_ms={:.3}",
                self.count,
                ms(self.total_nanos),
                ms(self.max_nanos),
                ms(self.p50()),
                ms(self.p99()),
            )
        }
    }

    /// Timer for one collection.
    pub(crate) struct Timer {
        #[cfg(feature = "std")]
        start: Instant,
    }

    impl Timer {
        pub(crate) fn start() -> Self {
            #[cfg(feature = "std")]
            {
                Self {
                    start: Instant::now(),
                }
            }
            #[cfg(not(feature = "std"))]
            Self {}
        }

        /// Nanoseconds since the start.
        pub(crate) fn total(&self) -> u64 {
            #[cfg(feature = "std")]
            {
                nanos(self.start.elapsed())
            }
            #[cfg(not(feature = "std"))]
            0
        }
    }

    /// When the mutator last resumed: the end of the previous collection,
    /// or the context's creation. Pacing divides allocation by this time.
    pub(crate) struct MutatorClock {
        #[cfg(feature = "std")]
        since: Cell<Instant>,
    }

    impl MutatorClock {
        pub(crate) fn new() -> Self {
            Self {
                #[cfg(feature = "std")]
                since: Cell::new(Instant::now()),
            }
        }

        /// Nanoseconds the mutator ran before `timer` started. `windowed`
        /// paces on it only with `std`.
        #[cfg_attr(not(feature = "std"), allow(dead_code))]
        pub(crate) fn ran_before(&self, timer: &Timer) -> u64 {
            #[cfg(feature = "std")]
            {
                nanos(timer.start.saturating_duration_since(self.since.get()))
            }
            #[cfg(not(feature = "std"))]
            {
                let _ = timer;
                0
            }
        }

        /// The mutator resumes now.
        pub(crate) fn resume(&self) {
            #[cfg(feature = "std")]
            self.since.set(Instant::now());
        }
    }

    /// `d` in whole nanoseconds, saturating.
    #[cfg(feature = "std")]
    fn nanos(d: core::time::Duration) -> u64 {
        u64::try_from(d.as_nanos()).unwrap_or(u64::MAX)
    }

    #[cfg(test)]
    mod tests {
        use super::PauseStats;

        /// Pause percentiles come from a fixed-size histogram, at most 1/8
        /// above the true value and never below it.
        #[test]
        fn pause_percentiles_are_bounded_and_close() {
            let mut pauses = PauseStats::default();
            for nanos in 1..=1000u64 {
                pauses.record(nanos * 1000);
            }
            for (percent, truth) in [(50, 500_000u64), (99, 990_000)] {
                let p = pauses.percentile(percent);
                assert!(
                    p >= truth && p <= truth + truth / 8,
                    "p{percent} = {p}, true {truth}"
                );
            }
            assert_eq!(pauses.percentile(100), 1_000_000);
            let mut extreme = PauseStats::default();
            extreme.record(u64::MAX);
            extreme.record(0);
            assert_eq!(extreme.p99(), u64::MAX);
            assert_eq!(extreme.percentile(50), 0);
        }
    }
}
