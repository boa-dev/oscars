//! [`Write`], the proof that a value may be mutated, and its projections:
//! [`field!`](crate::field), [`variant!`](crate::variant),
//! [`Write::unbox`] and [`Write::get`]. The design is in the
//! [`cell`](super::cell) module docs.

use core::ops::Deref;

use rust_alloc::boxed::Box;

/// A `T` that may be mutated through `&self`: the write barrier of the heap
/// object holding it has run, or it is not in the heap at all.
///
/// Only `&Write<T>` exists. It comes from the handle's `Gc::write`, from a
/// projection of another `&Write` ([`field!`](crate::field),
/// [`variant!`](crate::variant), [`unbox`](Self::unbox),
/// [`get`](Self::get)), from [`from_mut`](Self::from_mut), or from the
/// `unsafe` [`assume`](Self::assume). Interior mutability of heap values
/// ([`GcRefCell`](super::GcRefCell), [`GcCell`](super::GcCell), `WeakMap`,
/// `WeakSet`) is reachable only through it. It derefs to `T` for reads.
///
/// A `&Write` or a guard borrowed from one must not be used across a
/// collection: a collection resets the barrier state it proves.
///
/// `non_exhaustive`, so no `Write` is built outside this crate.
#[repr(transparent)]
#[non_exhaustive]
pub struct Write<T: ?Sized> {
    /// Public only for [`field!`](crate::field)'s pattern.
    #[doc(hidden)]
    pub __inner: T,
}

impl<T: ?Sized> Write<T> {
    /// Asserts that `value` may be mutated without a barrier.
    ///
    /// For values outside the heap — owned by a root, the stack, or a Rust
    /// value the collector does not allocate — and for projections the safe
    /// ones ([`field!`](crate::field), [`variant!`](crate::variant),
    /// [`unbox`](Self::unbox), [`get`](Self::get)) cannot express.
    ///
    /// # Safety
    ///
    /// Either `value` is not inside a GC heap object, or the write barrier of
    /// the heap object containing it has run (`Gc::write`) since the last
    /// collection, and the result is not used across the next one. A value
    /// shared by several heap objects (behind an `Rc`) needs every one's
    /// barrier.
    #[inline(always)]
    #[must_use]
    pub unsafe fn assume(value: &T) -> &Self {
        // SAFETY: `repr(transparent)` over `T`.
        unsafe { &*(core::ptr::from_ref(value) as *const Self) }
    }

    /// Exclusive access is its own proof: no `&mut` into a heap object
    /// exists outside a collection except through a `Write` of that object,
    /// so `value` is either off the heap or already covered.
    #[inline(always)]
    #[must_use]
    pub fn from_mut(value: &mut T) -> &Self {
        // SAFETY: a `&mut` into a heap object only comes from a `Write` of it.
        unsafe { Self::assume(value) }
    }
}

impl<T: ?Sized> Write<Box<T>> {
    /// Projects onto the boxed value. A `Box` owns its value alone, so the
    /// barrier that covers the box covers the value. An `Rc` has no such
    /// projection: its value may be shared with objects whose barriers did
    /// not run.
    #[inline(always)]
    #[must_use]
    pub fn unbox(&self) -> &Write<T> {
        // SAFETY: the value is owned by the box this `Write` covers.
        unsafe { Write::assume(&**self) }
    }
}

impl<T> Write<[T]> {
    /// Projects onto element `index`, stored inline in the slice; `None` if
    /// out of bounds.
    #[inline(always)]
    #[must_use]
    pub fn get(&self, index: usize) -> Option<&Write<T>> {
        (**self).get(index).map(|element| {
            // SAFETY: the element is stored inline in the slice this `Write`
            // covers.
            unsafe { Write::assume(element) }
        })
    }
}

impl<T: ?Sized> Deref for Write<T> {
    type Target = T;

    #[inline(always)]
    fn deref(&self) -> &T {
        &self.__inner
    }
}

impl<T: core::fmt::Debug + ?Sized> core::fmt::Debug for Write<T> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        core::fmt::Debug::fmt(&self.__inner, f)
    }
}

/// Projects `&Write<S>` onto `&Write<F>` for a field `F` that the struct `S`
/// stores inline: `field!(write, S, name)`, or `field!(write, S, 0)` for a
/// tuple struct.
///
/// The field shares the struct's heap object, so the struct's barrier
/// covers it. The macro matches a struct pattern, which never goes through
/// `Deref` (a `Gc` or `Rc` field cannot be crossed) and which edition 2024
/// rejects when `S` is behind a reference, so it is safe. An enum variant
/// fails to compile (the pattern is refutable); use
/// [`variant!`](crate::variant) for those.
///
/// ```
/// # #[cfg(feature = "windowed")] {
/// use oscars::windowed::{Finalize, GcContext, GcRefCell, Trace, field};
///
/// #[derive(Trace, Finalize)]
/// struct Env {
///     slots: GcRefCell<Vec<u32>>,
/// }
///
/// let ctx = GcContext::default();
/// ctx.mutate(|mc| {
///     let env = mc.alloc(Env { slots: GcRefCell::new(Vec::new()) });
///     field!(env.write(), Env, slots).borrow_mut().push(1);
///     assert_eq!(*env.slots.borrow(), [1]);
/// });
/// # }
/// ```
#[macro_export]
macro_rules! field {
    ($write:expr, $type:path, $field:tt) => {
        match $write {
            &$crate::collectors::traced::Write {
                __inner:
                    $type {
                        $field: ref __field,
                        ..
                    },
                ..
            } => {
                // SAFETY: `__field` is stored inline in the value the
                // `Write` covers: struct patterns never go through `Deref`.
                unsafe { $crate::collectors::traced::Write::assume(__field) }
            }
        }
    };
}

/// Projects `&Write<E>` onto `Option<&Write<F>>` for the one field `F` of
/// the tuple variant `E::V`: `variant!(write, E::V)`, `None` for any other
/// variant.
///
/// Safe for the reasons [`field!`](crate::field) is: the field is stored
/// inline in the enum the `Write` covers, a tuple-variant pattern never
/// goes through `Deref`, and edition 2024 rejects it when `E` is behind a
/// reference.
///
/// ```
/// # #[cfg(feature = "windowed")] {
/// use oscars::windowed::{Finalize, GcContext, GcRefCell, Trace, variant};
///
/// #[derive(Trace, Finalize)]
/// enum Env {
///     Empty,
///     Slots(GcRefCell<Vec<u32>>),
/// }
///
/// let ctx = GcContext::default();
/// ctx.mutate(|mc| {
///     let env = mc.alloc(Env::Slots(GcRefCell::new(Vec::new())));
///     if let Some(slots) = variant!(env.write(), Env::Slots) {
///         slots.borrow_mut().push(1);
///     }
///     assert!(variant!(mc.alloc(Env::Empty).write(), Env::Slots).is_none());
/// });
/// # }
/// ```
#[macro_export]
macro_rules! variant {
    ($write:expr, $variant:path) => {
        match $write {
            &$crate::collectors::traced::Write {
                __inner: $variant(ref __field),
                ..
            } => {
                // SAFETY: `__field` is stored inline in the value the
                // `Write` covers: tuple-variant patterns never go through
                // `Deref`.
                ::core::option::Option::Some(unsafe {
                    $crate::collectors::traced::Write::assume(__field)
                })
            }
            #[allow(unreachable_patterns)]
            _ => ::core::option::Option::None,
        }
    };
}
