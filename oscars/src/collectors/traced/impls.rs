//! `Trace` for primitives and the standard containers.
//!
//! Containers trace each owned value with `trace_child` and relocate it with
//! `relocate_child`, so they are relocatable whatever they hold: a child that
//! cannot rewrite its own edges gets them pinned instead.

use rust_alloc::vec::Vec;

use super::{Relocator, Trace, Tracer};

macro_rules! empty_trace {
    ($($t:ty),* $(,)?) => {$(
        // SAFETY: these types contain no `Gc`, so there is nothing to rewrite.
        unsafe impl Trace for $t {
            #[inline]
            fn trace(&self, _: &mut Tracer<'_>) {}

            #[inline]
            fn is_relocatable(&self) -> bool {
                true
            }

            #[inline]
            fn needs_finalize() -> bool {
                false
            }
        }
    )*};
}

empty_trace!(
    core::sync::atomic::AtomicBool,
    core::sync::atomic::AtomicI8,
    core::sync::atomic::AtomicI16,
    core::sync::atomic::AtomicI32,
    core::sync::atomic::AtomicI64,
    core::sync::atomic::AtomicIsize,
    core::sync::atomic::AtomicU8,
    core::sync::atomic::AtomicU16,
    core::sync::atomic::AtomicU32,
    core::sync::atomic::AtomicU64,
    core::sync::atomic::AtomicUsize,
);

empty_trace!(
    (),
    bool,
    char,
    i8,
    i16,
    i32,
    i64,
    i128,
    isize,
    u8,
    u16,
    u32,
    u64,
    u128,
    usize,
    f32,
    f64,
    rust_alloc::string::String,
    core::any::TypeId,
    core::num::NonZeroUsize,
    core::num::NonZeroU32,
);

// SAFETY: contains no `Gc`. Unsized, so `needs_finalize` (which requires
// `Self: Sized`) is left at its default: it can never be asked of `str`.
unsafe impl Trace for str {
    #[inline]
    fn trace(&self, _: &mut Tracer<'_>) {}

    #[inline]
    fn is_relocatable(&self) -> bool {
        true
    }
}

/// `run_finalizer` and `finalize_fields` for a container, whose own
/// `Finalize` is empty: both run the finalizer of every value it owns,
/// which `$body` visits through `$this`. Given `$needs`, also
/// `needs_finalize`, which asks the owned values' types.
macro_rules! finalize_owned {
    (|$this:ident| $body:expr) => {
        #[inline]
        fn run_finalizer(&self) {
            self.finalize_fields();
        }

        #[inline]
        fn finalize_fields(&self) {
            let $this = self;
            $body
        }
    };
    ($needs:expr, |$this:ident| $body:expr) => {
        finalize_owned!(|$this| $body);

        #[inline]
        fn needs_finalize() -> bool {
            $needs
        }
    };
}

/// `needs_finalize` for a type that runs no finalizer of what it holds: a
/// handle, or shared contents (`Rc`) whose finalizers never run through
/// one owner.
macro_rules! no_finalize {
    () => {
        #[inline]
        fn needs_finalize() -> bool {
            false
        }
    };
}

/// Containers whose elements are reachable through `iter` / `iter_mut`.
/// Items after the type are added to the impl. `@unsized` omits
/// `needs_finalize`, which requires `Self: Sized`.
macro_rules! sequence_trace {
    (@unsized [$($generics:tt)*] $t:ty) => {
        sequence_trace!(@impl [$($generics)*] $t;);
    };
    (@impl $(#[$meta:meta])* [$($generics:tt)*] $t:ty; $($extra:tt)*) => {
        $(#[$meta])*
        // SAFETY: traces and relocates every element.
        unsafe impl<$($generics)*> Trace for $t {
            #[inline]
            fn trace(&self, tracer: &mut Tracer<'_>) {
                for v in self.iter() {
                    tracer.trace_child(v);
                }
            }

            #[inline]
            fn is_relocatable(&self) -> bool {
                true
            }

            #[inline]
            fn relocate(&mut self, relocator: &mut Relocator<'_>) {
                for v in self.iter_mut() {
                    relocator.relocate_child(v);
                }
            }

            finalize_owned!(|this| for v in this.iter() {
                v.run_finalizer();
            });

            $($extra)*
        }
    };
    ($(#[$meta:meta])* [$($generics:tt)*] $t:ty $(; $($extra:tt)*)?) => {
        sequence_trace!(@impl $(#[$meta])* [$($generics)*] $t;
            #[inline]
            fn needs_finalize() -> bool {
                T::needs_finalize()
            }

            $($($extra)*)?
        );
    };
}

sequence_trace!([T: Trace] Vec<T>);
sequence_trace!([T: Trace] Option<T>);
sequence_trace!([T: Trace, const N: usize] [T; N]);
sequence_trace!(@unsized [T: Trace] [T]);
sequence_trace!([T: Trace] rust_alloc::collections::VecDeque<T>);
sequence_trace!(#[cfg(feature = "arrayvec")] [T: Trace, const N: usize] arrayvec::ArrayVec<T, N>);
sequence_trace!(#[cfg(feature = "thin-vec")] [T: Trace] thin_vec::ThinVec<T>);
sequence_trace!([T: Trace] rust_alloc::boxed::Box<[T]>);

// `Box<T>` for sized `T`, `Box<[T]>` and `Box<str>` rather than one impl for
// `T: ?Sized`: `needs_finalize` can only ask a sized `T`, and the answer
// matters, since boxes are common fields. A `Box<dyn Trait>` field needs
// its own impl in the crate defining `Trait` (legal: `Box` is fundamental).
//
// SAFETY: forwards to the boxed value.
unsafe impl<T: Trace> Trace for rust_alloc::boxed::Box<T> {
    #[inline]
    fn trace(&self, tracer: &mut Tracer<'_>) {
        tracer.trace_child(&**self);
    }

    #[inline]
    fn is_relocatable(&self) -> bool {
        true
    }

    #[inline]
    fn relocate(&mut self, relocator: &mut Relocator<'_>) {
        relocator.relocate_child(&mut **self);
    }

    finalize_owned!(T::needs_finalize(), |this| (**this).run_finalizer());
}

empty_trace!(rust_alloc::boxed::Box<str>);

// `Cell` around a primitive holds no edge, so it needs no write barrier.
// Anything else in a heap value takes `GcCell` or `GcRefCell`, which mutate
// only through a `Write` (see `cell.rs`); `RefCell` has no impl.
empty_trace!(
    core::cell::Cell<bool>,
    core::cell::Cell<char>,
    core::cell::Cell<i8>,
    core::cell::Cell<i16>,
    core::cell::Cell<i32>,
    core::cell::Cell<i64>,
    core::cell::Cell<i128>,
    core::cell::Cell<isize>,
    core::cell::Cell<u8>,
    core::cell::Cell<u16>,
    core::cell::Cell<u32>,
    core::cell::Cell<u64>,
    core::cell::Cell<u128>,
    core::cell::Cell<usize>,
    core::cell::Cell<f32>,
    core::cell::Cell<f64>,
);

// SAFETY: values are traced and relocated; keys are pinned, since a key
// cannot be rewritten in place without breaking the table.
unsafe impl<K: Trace, V: Trace, S> Trace for hashbrown::HashMap<K, V, S> {
    #[inline]
    fn trace(&self, tracer: &mut Tracer<'_>) {
        for (k, v) in self {
            tracer.pinned(|tracer| k.trace(tracer));
            tracer.trace_child(v);
        }
    }

    #[inline]
    fn is_relocatable(&self) -> bool {
        true
    }

    #[inline]
    fn relocate(&mut self, relocator: &mut Relocator<'_>) {
        for v in self.values_mut() {
            relocator.relocate_child(v);
        }
    }

    finalize_owned!(
        K::needs_finalize() || V::needs_finalize(),
        |this| for (k, v) in this {
            k.run_finalizer();
            v.run_finalizer();
        }
    );
}

// SAFETY: every element is pinned, so there is nothing to rewrite.
unsafe impl<T: Trace, S> Trace for hashbrown::HashSet<T, S> {
    #[inline]
    fn trace(&self, tracer: &mut Tracer<'_>) {
        tracer.pinned(|tracer| {
            for v in self {
                v.trace(tracer);
            }
        });
    }

    #[inline]
    fn is_relocatable(&self) -> bool {
        true
    }

    finalize_owned!(T::needs_finalize(), |this| for v in this {
        v.run_finalizer();
    });
}

macro_rules! tuple_trace {
    ($($T:ident . $idx:tt),+) => {
        // SAFETY: traces and relocates every field.
        unsafe impl<$($T: Trace),+> Trace for ($($T,)+) {
            #[inline]
            fn trace(&self, tracer: &mut Tracer<'_>) {
                $(tracer.trace_child(&self.$idx);)+
            }

            #[inline]
            fn is_relocatable(&self) -> bool {
                true
            }

            #[inline]
            fn relocate(&mut self, relocator: &mut Relocator<'_>) {
                $(relocator.relocate_child(&mut self.$idx);)+
            }

            finalize_owned!(false $(|| $T::needs_finalize())+, |this| {
                $(this.$idx.run_finalizer();)+
            });
        }
    };
}

tuple_trace!(A.0);
tuple_trace!(A.0, B.1);
tuple_trace!(A.0, B.1, C.2);
tuple_trace!(A.0, B.1, C.2, D.3);
tuple_trace!(A.0, B.1, C.2, D.3, E.4);
tuple_trace!(A.0, B.1, C.2, D.3, E.4, F.5);
tuple_trace!(A.0, B.1, C.2, D.3, E.4, F.5, G.6);
tuple_trace!(A.0, B.1, C.2, D.3, E.4, F.5, G.6, H.7);
tuple_trace!(A.0, B.1, C.2, D.3, E.4, F.5, G.6, H.7, I.8);
tuple_trace!(A.0, B.1, C.2, D.3, E.4, F.5, G.6, H.7, I.8, J.9);
tuple_trace!(A.0, B.1, C.2, D.3, E.4, F.5, G.6, H.7, I.8, J.9, K.10);
tuple_trace!(A.0, B.1, C.2, D.3, E.4, F.5, G.6, H.7, I.8, J.9, K.10, L.11);

// SAFETY: the contents are shared, so they cannot be rewritten through one
// owner; everything they point at is pinned instead.
unsafe impl<T: Trace> Trace for rust_alloc::rc::Rc<T> {
    #[inline]
    fn trace(&self, tracer: &mut Tracer<'_>) {
        tracer.pinned(|tracer| (**self).trace(tracer));
    }

    #[inline]
    fn is_relocatable(&self) -> bool {
        true
    }

    no_finalize!();
}

// SAFETY: the referent is borrowed, so it cannot be rewritten through the
// reference; everything it points at is pinned instead. Its owner runs its
// finalizers. `'static` only: a heap object or a `'static` root holding a
// shorter borrow would trace it after it dangles.
unsafe impl<T: Trace + ?Sized> Trace for &'static T {
    #[inline]
    fn trace(&self, tracer: &mut Tracer<'_>) {
        tracer.pinned(|tracer| (**self).trace(tracer));
    }

    #[inline]
    fn is_relocatable(&self) -> bool {
        true
    }

    no_finalize!();
}

// SAFETY: forwards to both variants.
unsafe impl<T: Trace, E: Trace> Trace for Result<T, E> {
    #[inline]
    fn trace(&self, tracer: &mut Tracer<'_>) {
        match self {
            Ok(v) => tracer.trace_child(v),
            Err(e) => tracer.trace_child(e),
        }
    }

    #[inline]
    fn is_relocatable(&self) -> bool {
        true
    }

    #[inline]
    fn relocate(&mut self, relocator: &mut Relocator<'_>) {
        match self {
            Ok(v) => relocator.relocate_child(v),
            Err(e) => relocator.relocate_child(e),
        }
    }

    finalize_owned!(
        T::needs_finalize() || E::needs_finalize(),
        |this| match this {
            Ok(v) => v.run_finalizer(),
            Err(e) => e.run_finalizer(),
        }
    );
}

#[cfg(feature = "std")]
mod std_impls {
    use super::{Relocator, Trace, Tracer};

    // SAFETY: values are traced and relocated; keys are pinned.
    unsafe impl<K: Trace, V: Trace, S> Trace for std::collections::HashMap<K, V, S> {
        #[inline]
        fn trace(&self, tracer: &mut Tracer<'_>) {
            for (k, v) in self {
                tracer.pinned(|tracer| k.trace(tracer));
                tracer.trace_child(v);
            }
        }

        #[inline]
        fn is_relocatable(&self) -> bool {
            true
        }

        #[inline]
        fn relocate(&mut self, relocator: &mut Relocator<'_>) {
            for v in self.values_mut() {
                relocator.relocate_child(v);
            }
        }

        finalize_owned!(
            K::needs_finalize() || V::needs_finalize(),
            |this| for (k, v) in this {
                k.run_finalizer();
                v.run_finalizer();
            }
        );
    }

    // SAFETY: every element is pinned, so there is nothing to rewrite.
    unsafe impl<T: Trace, S> Trace for std::collections::HashSet<T, S> {
        #[inline]
        fn trace(&self, tracer: &mut Tracer<'_>) {
            tracer.pinned(|tracer| {
                for v in self {
                    v.trace(tracer);
                }
            });
        }

        #[inline]
        fn is_relocatable(&self) -> bool {
            true
        }

        finalize_owned!(T::needs_finalize(), |this| for v in this {
            v.run_finalizer();
        });
    }

    empty_trace!(std::path::PathBuf);
}

// SAFETY: a `rc::Weak` is not traced through, so it owns no edges.
unsafe impl<T: Trace + ?Sized> Trace for rust_alloc::rc::Weak<T> {
    #[inline]
    fn trace(&self, _: &mut Tracer<'_>) {}

    #[inline]
    fn is_relocatable(&self) -> bool {
        true
    }

    no_finalize!();
}

// SAFETY: an owned value is traced and relocated; a borrowed one is shared,
// so what it points at is pinned instead. `'static` only, as for `&T`.
unsafe impl<T> Trace for rust_alloc::borrow::Cow<'static, T>
where
    T: Trace + rust_alloc::borrow::ToOwned + ?Sized,
    T::Owned: Trace,
{
    #[inline]
    fn trace(&self, tracer: &mut Tracer<'_>) {
        match self {
            rust_alloc::borrow::Cow::Borrowed(b) => tracer.pinned(|tracer| b.trace(tracer)),
            rust_alloc::borrow::Cow::Owned(o) => tracer.trace_child(o),
        }
    }

    #[inline]
    fn is_relocatable(&self) -> bool {
        true
    }

    #[inline]
    fn relocate(&mut self, relocator: &mut Relocator<'_>) {
        if let rust_alloc::borrow::Cow::Owned(o) = self {
            relocator.relocate_child(o);
        }
    }

    finalize_owned!(T::Owned::needs_finalize(), |this| {
        if let rust_alloc::borrow::Cow::Owned(o) = this {
            o.run_finalizer();
        }
    });
}

#[cfg(feature = "icu")]
mod icu_trace {
    use super::{Trace, Tracer};

    empty_trace!(icu_locale_core::LanguageIdentifier, icu_locale_core::Locale);
}
