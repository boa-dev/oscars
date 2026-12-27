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
