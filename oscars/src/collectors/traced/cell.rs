//! Interior mutability for heap values, and the write barrier it enforces.
//!
//! A [`GcRefCell`] is a `RefCell` the collector can trace through, and a
//! [`GcCell`] a `Cell`. The guards support *projection*: narrowing a borrow
//! to a field or a downcast while the borrow flag stays held.
//!
//! # Write barriers by type
//!
//! A generational collector needs a barrier: before an object that may be
//! old stores a reference, it must be logged, or the next nursery collection
//! frees what the store reached. `windowed` has no barrier, but enforces the
//! rule with the same types, so code is written once:
//!
//! - A `Gc` derefs to `&T` only, so a heap value changes only through
//!   interior mutability. Every interior-mutable type that can hold an edge
//!   ([`GcRefCell`], [`GcCell`], `WeakMap`, `WeakSet`) mutates only through
//!   `&Write<Self>` ([`Write`]). `std`'s `Cell` implements `Trace` only
//!   around primitives, and `RefCell` not at all.
//! - `Gc::write(&self) -> &Write<T>` runs the barrier (windowed does
//!   nothing) and is the only safe source of a
//!   `Write` for a heap value.
//! - [`field!`](crate::field) projects `&Write<S>` onto `&Write<F>` for a
//!   field stored inline, so one barrier covers every cell of an object.
//!   The same holds for the other data an object owns alone:
//!   [`variant!`](crate::variant) projects onto a tuple variant's field
//!   (`Option<&Write<F>>`), [`Write::unbox`] onto a `Box`'s value and
//!   [`Write::get`] onto a slice element. None crosses a `Gc` or a
//!   reference (`ui` tests pin it), and an `Rc` has no projection: its
//!   value may be shared with objects whose barriers did not run.
//! - `&mut` is its own proof ([`Write::from_mut`], [`GcRefCell::get_mut`]):
//!   outside a collection, `&mut` into a heap value only exists through a
//!   `Write` of it.
//! - Values outside the heap (owned by a root, the stack or a Rust struct)
//!   that are reached through `&` use the `unsafe` [`Write::assume`]. It's
//!   one `unsafe` method rather than a second, unchecked cell type, because
//!   such a type could be put inside a heap object and mutated with no
//!   barrier and no `unsafe` anywhere.
//! - Shared borrows ([`GcRefCell::borrow`], [`GcCell::get`]) need nothing.
//!
//! A `Write`, and a guard borrowed from one, must not be used across a
//! collection: see `collect_at_safepoint`.

use core::cell::{BorrowError, BorrowMutError, Cell, Ref, RefCell, RefMut};
use core::ops::{Deref, DerefMut};

use super::barrier::Write;
use super::trace::{Finalize, Relocator, Trace, Tracer};

/// A GC-aware [`RefCell`]. Borrowed mutably through
/// [`Write<GcRefCell<T>>::borrow_mut`](Write::borrow_mut).
pub struct GcRefCell<T: Trace + ?Sized> {
    inner: RefCell<T>,
}

impl<T: Trace> GcRefCell<T> {
    #[inline]
    pub fn new(value: T) -> Self {
        Self {
            inner: RefCell::new(value),
        }
    }

    /// Consumes the cell, returning the wrapped value.
    #[inline]
    pub fn into_inner(self) -> T {
        self.inner.into_inner()
    }
}

impl<T: Trace + ?Sized> GcRefCell<T> {
    /// Immutably borrows the value.
    ///
    /// # Panics
    /// If the value is currently mutably borrowed.
    #[inline]
    pub fn borrow(&self) -> GcRef<'_, T> {
        GcRef(self.inner.borrow())
    }

    /// Immutably borrows, returning an error instead of panicking.
    ///
    /// # Errors
    /// If the value is currently mutably borrowed.
    #[inline]
    pub fn try_borrow(&self) -> Result<GcRef<'_, T>, BorrowError> {
        self.inner.try_borrow().map(GcRef)
    }

    /// The value, through exclusive access (see [`Write::from_mut`]).
    #[inline]
    pub fn get_mut(&mut self) -> &mut T {
        self.inner.get_mut()
    }
}

impl<T: Trace + ?Sized> Write<GcRefCell<T>> {
    /// Mutably borrows the value.
    ///
    /// # Panics
    /// If the value is currently borrowed.
    #[inline]
    pub fn borrow_mut(&self) -> GcRefMut<'_, T> {
        GcRefMut(self.inner.borrow_mut())
    }

    /// Mutably borrows, returning an error instead of panicking.
    ///
    /// # Errors
    /// If the value is currently borrowed.
    #[inline]
    pub fn try_borrow_mut(&self) -> Result<GcRefMut<'_, T>, BorrowMutError> {
        self.inner.try_borrow_mut().map(GcRefMut)
    }
}

impl<T: Trace> Write<GcRefCell<T>> {
    /// Replaces the wrapped value, returning the old one.
    ///
    /// # Panics
    /// If the value is currently borrowed.
    #[inline]
    pub fn replace(&self, value: T) -> T {
        self.inner.replace(value)
    }
}

impl<T: Trace + Default> Default for GcRefCell<T> {
    #[inline]
    fn default() -> Self {
        Self::new(T::default())
    }
}

impl<T: Trace + Clone> Clone for GcRefCell<T> {
    #[inline]
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

impl<T: Trace + core::fmt::Debug + ?Sized> core::fmt::Debug for GcRefCell<T> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        core::fmt::Debug::fmt(&self.inner, f)
    }
}

// SAFETY: forwards to the contained value. The borrow flag is not an edge.
//
// `borrow()` panics if a `Trace` impl re-enters a cell that is already
// mutably borrowed; that is a bug in the impl, not here.
//
// Sized `T` only, so `needs_finalize` can ask `T`.
unsafe impl<T: Trace> Trace for GcRefCell<T> {
    #[inline]
    fn trace(&self, tracer: &mut Tracer<'_>) {
        tracer.trace_child(&*self.inner.borrow());
    }

    #[inline]
    fn is_relocatable(&self) -> bool {
        true
    }

    #[inline]
    fn relocate(&mut self, relocator: &mut Relocator<'_>) {
        relocator.relocate_child(self.inner.get_mut());
    }

    #[inline]
    fn run_finalizer(&self) {
        self.finalize_fields();
    }

    #[inline]
    fn finalize_fields(&self) {
        self.inner.borrow().run_finalizer();
    }

    #[inline]
    fn needs_finalize() -> bool {
        T::needs_finalize()
    }
}
impl<T: Trace + ?Sized> Finalize for GcRefCell<T> {
    fn custom() -> bool {
        false
    }
}

/// A GC-aware [`Cell`]. Set through
/// [`Write<GcCell<T>>::set`](Write::set).
#[derive(Default)]
pub struct GcCell<T>(Cell<T>);

impl<T> GcCell<T> {
    #[inline]
    pub const fn new(value: T) -> Self {
        Self(Cell::new(value))
    }

    /// Consumes the cell, returning the wrapped value.
    #[inline]
    pub fn into_inner(self) -> T {
        self.0.into_inner()
    }

    /// The value, through exclusive access (see [`Write::from_mut`]).
    #[inline]
    pub fn get_mut(&mut self) -> &mut T {
        self.0.get_mut()
    }
}

impl<T: Copy> GcCell<T> {
    /// A copy of the value.
    #[inline]
    pub fn get(&self) -> T {
        self.0.get()
    }
}

impl<T> Write<GcCell<T>> {
    #[inline]
    pub fn set(&self, value: T) {
        self.0.set(value);
    }

    /// Replaces the value, returning the old one.
    #[inline]
    pub fn replace(&self, value: T) -> T {
        self.0.replace(value)
    }
}

impl<T: Default> Write<GcCell<T>> {
    /// Takes the value, leaving `T::default()`.
    #[inline]
    pub fn take(&self) -> T {
        self.0.take()
    }
}

impl<T: Copy> Clone for GcCell<T> {
    #[inline]
    fn clone(&self) -> Self {
        Self::new(self.get())
    }
}

impl<T: Copy + core::fmt::Debug> core::fmt::Debug for GcCell<T> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        core::fmt::Debug::fmt(&self.0, f)
    }
}

// SAFETY: forwards to the contained value, read in place rather than
// copied out, so `T` need not be `Copy`. Tracing never mutates, and no
// `&mut` to the contents exists while the collector traces.
unsafe impl<T: Trace> Trace for GcCell<T> {
    #[inline]
    fn trace(&self, tracer: &mut Tracer<'_>) {
        // SAFETY: tracing never runs while a `&mut` to the contents exists.
        tracer.trace_child(unsafe { &*self.0.as_ptr() });
    }

    #[inline]
    fn is_relocatable(&self) -> bool {
        true
    }

    #[inline]
    fn relocate(&mut self, relocator: &mut Relocator<'_>) {
        relocator.relocate_child(self.0.get_mut());
    }

    #[inline]
    fn run_finalizer(&self) {
        self.finalize_fields();
    }

    #[inline]
    fn finalize_fields(&self) {
        if Self::finalizes_value() {
            // A finalizer can reach this cell through a `Gc` to its owner and
            // replace the value under a `&T` into the cell. So it runs on a
            // bitwise copy, which nothing aliases; the copy is never dropped
            // and, without drop glue, owns nothing a replacement frees.
            // SAFETY: no `&mut` to the contents exists while finalizers
            // run, and `T` has no drop glue (`finalizes_value`).
            let copy = core::mem::ManuallyDrop::new(unsafe { self.0.as_ptr().read() });
            copy.run_finalizer();
        }
    }

    #[inline]
    fn needs_finalize() -> bool {
        Self::finalizes_value()
    }
}

impl<T: Trace> GcCell<T> {
    /// Whether the value has a finalizer to run.
    ///
    /// # Panics
    /// If it has one and drop glue: such a value cannot be copied out to
    /// finalize (see `finalize_fields`). Put it in a [`GcRefCell`] instead.
    fn finalizes_value() -> bool {
        let needs = T::needs_finalize();
        assert!(
            !needs || !core::mem::needs_drop::<T>(),
            "GcCell<{}> cannot finalize a value with drop glue; use GcRefCell",
            core::any::type_name::<T>()
        );
        needs
    }
}
impl<T> Finalize for GcCell<T> {
    fn custom() -> bool {
        false
    }
}

/// Shared borrow guard from [`GcRefCell::borrow`].
pub struct GcRef<'a, T: ?Sized>(Ref<'a, T>);

impl<'a, T: ?Sized> GcRef<'a, T> {
    /// Narrows the borrow to a component of the value.
    ///
    /// The borrow flag stays held for as long as the returned guard lives.
    #[inline]
    pub fn map<U: ?Sized, F>(orig: GcRef<'a, T>, f: F) -> GcRef<'a, U>
    where
        F: FnOnce(&T) -> &U,
    {
        GcRef(Ref::map(orig.0, f))
    }

    /// Narrows the borrow, returning the original guard on failure.
    ///
    /// # Errors
    /// Returns the untouched guard if `f` yields `None`.
    #[inline]
    pub fn try_map<U: ?Sized, F>(orig: GcRef<'a, T>, f: F) -> Result<GcRef<'a, U>, GcRef<'a, T>>
    where
        F: FnOnce(&T) -> Option<&U>,
    {
        Ref::filter_map(orig.0, f).map(GcRef).map_err(GcRef)
    }

    /// Like [`try_map`](Self::try_map) but discards the original borrow on
    /// failure.
    #[inline]
    pub fn filter_map<U: ?Sized, F>(orig: GcRef<'a, T>, f: F) -> Option<GcRef<'a, U>>
    where
        F: FnOnce(&T) -> Option<&U>,
    {
        Self::try_map(orig, f).ok()
    }
}

impl<'a, T: ?Sized> GcRef<'a, T> {
    /// Reinterprets the borrow as one of `U`.
    ///
    /// # Safety
    /// The contents must actually be a `U`.
    #[inline]
    #[must_use]
    pub unsafe fn cast<U>(orig: GcRef<'a, T>) -> GcRef<'a, U> {
        // SAFETY: upheld by the caller.
        GcRef::map(orig, |v| unsafe { &*core::ptr::from_ref(v).cast::<U>() })
    }
}

impl<T: ?Sized> Deref for GcRef<'_, T> {
    type Target = T;

    #[inline]
    fn deref(&self) -> &T {
        &self.0
    }
}

impl<T: core::fmt::Debug + ?Sized> core::fmt::Debug for GcRef<'_, T> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        core::fmt::Debug::fmt(&*self.0, f)
    }
}

/// Exclusive borrow guard from
/// [`Write<GcRefCell<T>>::borrow_mut`](Write::borrow_mut).
pub struct GcRefMut<'a, T: ?Sized>(RefMut<'a, T>);

impl<'a, T: ?Sized> GcRefMut<'a, T> {
    /// Narrows the borrow to a component of the value.
    #[inline]
    pub fn map<U: ?Sized, F>(orig: GcRefMut<'a, T>, f: F) -> GcRefMut<'a, U>
    where
        F: FnOnce(&mut T) -> &mut U,
    {
        GcRefMut(RefMut::map(orig.0, f))
    }

    /// Narrows the borrow, returning the original guard on failure.
    ///
    /// # Errors
    /// Returns the untouched guard if `f` yields `None`.
    #[inline]
    pub fn try_map<U: ?Sized, F>(
        orig: GcRefMut<'a, T>,
        f: F,
    ) -> Result<GcRefMut<'a, U>, GcRefMut<'a, T>>
    where
        F: FnOnce(&mut T) -> Option<&mut U>,
    {
        RefMut::filter_map(orig.0, f)
            .map(GcRefMut)
            .map_err(GcRefMut)
    }

    /// Like [`try_map`](Self::try_map) but discards the original borrow on
    /// failure.
    #[inline]
    pub fn filter_map<U: ?Sized, F>(orig: GcRefMut<'a, T>, f: F) -> Option<GcRefMut<'a, U>>
    where
        F: FnOnce(&mut T) -> Option<&mut U>,
    {
        Self::try_map(orig, f).ok()
    }
}

impl<'a, T: ?Sized> GcRefMut<'a, T> {
    /// Reinterprets the borrow as one of `U`.
    ///
    /// # Safety
    /// The contents must actually be a `U`.
    #[inline]
    #[must_use]
    pub unsafe fn cast<U>(orig: GcRefMut<'a, T>) -> GcRefMut<'a, U> {
        // SAFETY: upheld by the caller.
        GcRefMut::map(orig, |v| unsafe {
            &mut *core::ptr::from_mut(v).cast::<U>()
        })
    }
}

impl<T: ?Sized> Deref for GcRefMut<'_, T> {
    type Target = T;

    #[inline]
    fn deref(&self) -> &T {
        &self.0
    }
}

impl<T: ?Sized> DerefMut for GcRefMut<'_, T> {
    #[inline]
    fn deref_mut(&mut self) -> &mut T {
        &mut self.0
    }
}

impl<T: core::fmt::Debug + ?Sized> core::fmt::Debug for GcRefMut<'_, T> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        core::fmt::Debug::fmt(&*self.0, f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Pair {
        left: u32,
        right: u32,
    }
    // SAFETY: no edges.
    unsafe impl Trace for Pair {
        fn trace(&self, _: &mut Tracer<'_>) {}
    }
    impl Finalize for Pair {}

    /// A projected guard holds the cell's borrow until it drops, and a
    /// failed projection hands back a guard that still holds it.
    #[test]
    fn gc_ref_guards_project() {
        let mut owned = GcRefCell::new(Pair { left: 1, right: 2 });
        let cell = Write::from_mut(&mut owned);

        let left = GcRef::map(cell.borrow(), |p| &p.left);
        assert_eq!(*left, 1);
        assert!(
            cell.try_borrow_mut().is_err(),
            "projected guard still holds the borrow"
        );
        drop(left);

        {
            let mut right = GcRefMut::map(cell.borrow_mut(), |p| &mut p.right);
            *right = 20;
        }
        assert_eq!(cell.borrow().right, 20);

        let recovered = GcRef::try_map(cell.borrow(), |_| None::<&u32>)
            .expect_err("a failed projection returns the guard");
        assert_eq!(recovered.left, 1);
        assert!(
            cell.try_borrow_mut().is_err(),
            "the recovered guard still holds the borrow"
        );
        drop(recovered);
        assert!(
            cell.try_borrow_mut().is_ok(),
            "dropping the recovered guard releases the borrow"
        );
    }
}
