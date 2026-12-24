//! The window-scoped handle and its heap box.

use core::cell::Cell;
use core::marker::PhantomData;
use core::ptr::NonNull;

use super::{Finalize, Trace, Tracer, Write};
use crate::collectors::traced::mark::MarkBits;
use crate::collectors::traced::trace::sealed::{Edge, FromEdge};
use crate::collectors::traced::trace::{GcPointer, VTable};
use crate::collectors::traced::{ObjectId, Unsize, unsize_sealed};

/// Per-object header: a static vtable pointer (which carries the type id),
/// the allocation's identity, and the mark bit.
pub struct GcHeader {
    pub(crate) vtable: &'static VTable,
    /// Unique per allocation and never reused: this is [`Gc::identity`]. Set to
    /// [`ObjectId::FREED`] before the slot is released.
    pub(crate) alloc_id: ObjectId,
    pub(crate) marked: Cell<bool>,
}

impl GcHeader {
    /// A fresh, unmarked header.
    #[inline]
    pub(crate) fn new(vtable: &'static VTable, alloc_id: ObjectId) -> Self {
        Self {
            vtable,
            alloc_id,
            marked: Cell::new(false),
        }
    }

    /// Whether this slot no longer holds a live object: swept, but kept
    /// mapped for diagnostics.
    #[inline]
    pub(crate) fn is_dead(&self) -> bool {
        self.alloc_id.is_dead()
    }
}

impl MarkBits for GcHeader {
    #[inline]
    fn vtable(&self) -> &'static VTable {
        self.vtable
    }

    #[inline]
    fn id(&self) -> ObjectId {
        self.alloc_id
    }

    #[inline]
    fn is_marked(&self) -> bool {
        self.marked.get()
    }

    #[inline]
    fn try_mark(&self) -> bool {
        !self.marked.replace(true)
    }
}

/// Heap representation of a GC-managed value.
pub type GcBox<T> = crate::collectors::traced::trace::GcBox<GcHeader, T>;

impl<T: Trace + Finalize> GcBox<T> {
    #[inline(always)]
    pub(crate) fn new(value: T, alloc_id: ObjectId) -> Self {
        Self {
            header: GcHeader::new(VTable::of::<GcHeader, T>(), alloc_id),
            value,
        }
    }
}

/// A handle to a GC-managed value, valid for one mutation window.
///
/// `'gc` is generative per [`GcContext::mutate`](super::GcContext::mutate), so
/// a `Gc` cannot escape its window. Because collection is only reachable
/// between windows, every `Gc` is live for the whole of its own window by
/// construction — which is why there is no rooting, reference counting, or
/// root inference on this type.
///
/// It is a plain tag, not a borrow of the context: `obj.method(args, ctx)`
/// with a live handle compiles. It carries no liveness, so it is `Copy`.
///
/// It derefs to `&T`. Interior mutability of the value goes through
/// [`write`](Self::write), the barrier entry point both collectors share.
#[repr(transparent)]
pub struct Gc<'gc, T: ?Sized> {
    pub(crate) ptr: NonNull<GcBox<T>>,
    pub(crate) _marker: PhantomData<(&'gc (), *const T)>,
}

impl<T: ?Sized> Clone for Gc<'_, T> {
    #[inline]
    fn clone(&self) -> Self {
        *self
    }
}
impl<T: ?Sized> Copy for Gc<'_, T> {}

impl<T: ?Sized> Edge for Gc<'_, T> {
    #[inline]
    fn edge_ptr(&self) -> NonNull<u8> {
        self.erased()
    }
}

impl<T> FromEdge for Gc<'_, T> {
    #[inline]
    unsafe fn from_edge_ptr(ptr: NonNull<u8>) -> Self {
        Self::from_ptr(ptr.cast::<GcBox<T>>())
    }
}

impl<T: ?Sized> GcPointer for Gc<'_, T> {}

impl<T: ?Sized> unsize_sealed::Sealed for Gc<'_, T> {}

impl<'gc, T: ?Sized, U: ?Sized> Unsize<U> for Gc<'gc, T> {
    type From = *const GcBox<T>;
    type To = *const GcBox<U>;
    type Output = Gc<'gc, U>;

    #[inline]
    unsafe fn __unsize(self, coerce: fn(*const GcBox<T>) -> *const GcBox<U>) -> Gc<'gc, U> {
        // SAFETY: the caller's contract: the address is `self.ptr`'s.
        Gc::from_ptr(unsafe { NonNull::new_unchecked(coerce(self.ptr.as_ptr()).cast_mut()) })
    }
}

impl<'gc, T: ?Sized> Gc<'gc, T> {
    #[inline]
    pub(crate) fn from_ptr(ptr: NonNull<GcBox<T>>) -> Self {
        Self {
            ptr,
            _marker: PhantomData,
        }
    }

    /// Rebuilds a handle from a pointer produced by [`into_raw`](Self::into_raw).
    ///
    /// To coerce a sized handle to an unsized one, use
    /// [`unsize!`](crate::unsize), which needs no `unsafe`.
    ///
    /// # Safety
    /// `ptr` must come from `into_raw` on a still-live object in the same
    /// heap, and the caller must choose a lifetime no longer than that
    /// object's.
    #[inline]
    #[must_use]
    pub unsafe fn from_raw(ptr: NonNull<GcBox<T>>) -> Self {
        Self::from_ptr(ptr)
    }

    #[inline]
    pub(crate) fn erased(self) -> NonNull<u8> {
        self.ptr.cast::<u8>()
    }

    /// The write path into the object: proof, for its cells, that its write
    /// barrier ran. `windowed` is not generational and has no barrier, so
    /// this is a cast; a generational collector logs the object here. See
    /// [`Write`].
    #[inline(always)]
    #[must_use]
    pub fn write(&self) -> &Write<T> {
        // SAFETY: `windowed` has no barrier to run.
        unsafe { Write::assume(self) }
    }

    /// Pointer identity, as JavaScript object equality requires.
    #[inline]
    #[must_use]
    pub fn ptr_eq<U: ?Sized>(a: &Self, b: &Gc<'gc, U>) -> bool {
        a.ptr.cast::<u8>() == b.ptr.cast::<u8>()
    }

    /// Stable identity: unique per allocation in this heap, never reused.
    #[inline]
    #[must_use]
    pub fn identity(self) -> ObjectId {
        // SAFETY: the header is initialised for every live object.
        unsafe { (*self.ptr.cast::<GcBox<()>>().as_ptr()).header.alloc_id }
    }

    /// Whether the referent was allocated as `U`.
    #[inline]
    #[must_use]
    pub fn is<U: ?Sized>(self) -> bool {
        // SAFETY: the header is initialised for every live object.
        let vtable = unsafe { (*self.ptr.cast::<GcBox<()>>().as_ptr()).header.vtable };
        (vtable.type_id)() == typeid::of::<U>()
    }

    /// Reinterprets the handle as `Gc<'gc, U>`.
    ///
    /// # Safety
    ///
    /// The referent must actually be a `U`. Prefer [`downcast`](Self::downcast).
    #[inline]
    #[must_use]
    pub unsafe fn cast_unchecked<U: ?Sized>(self) -> Gc<'gc, U>
    where
        U: Sized,
    {
        Gc::from_ptr(self.ptr.cast::<GcBox<U>>())
    }

    /// Consumes the handle, returning an opaque heap pointer.
    ///
    /// Pair with [`from_raw`](Self::from_raw). Used at FFI boundaries, where
    /// a handle has to survive as a plain pointer. The object is **not**
    /// rooted by this — keep a [`PersistentRoot`](super::PersistentRoot) if
    /// it must outlive the window.
    #[inline]
    #[must_use]
    pub fn into_raw(self) -> NonNull<GcBox<T>> {
        self.ptr
    }

    /// The type-erased address, for identity and tracing.
    #[inline]
    #[must_use]
    pub fn into_erased_raw(self) -> NonNull<u8> {
        self.ptr.cast::<u8>()
    }

    /// Rebuilds a handle from [`into_erased_raw`](Self::into_erased_raw).
    ///
    /// # Safety
    /// `ptr` must come from `into_erased_raw` on a `Gc<'_, T>` whose referent
    /// is still live.
    #[inline]
    #[must_use]
    pub unsafe fn from_erased_raw(ptr: NonNull<u8>) -> Self
    where
        T: Sized,
    {
        Gc::from_ptr(ptr.cast::<GcBox<T>>())
    }

    /// Checked downcast. Returns `None` if the referent is not a `U`.
    ///
    /// The recorded type id is the one installed at allocation and is never
    /// rewritten, so erasing and re-widening cannot reinterpret a value as
    /// the wrong type.
    #[inline]
    #[must_use]
    pub fn downcast<U>(self) -> Option<Gc<'gc, U>> {
        // SAFETY: guarded by the type id check.
        self.is::<U>()
            .then(|| unsafe { self.cast_unchecked::<U>() })
    }
}

impl<T: ?Sized> core::ops::Deref for Gc<'_, T> {
    type Target = T;

    #[inline]
    fn deref(&self) -> &T {
        // Debug-only: costs a header load and a branch on every deref, which
        // is squarely on the mutator's hot path -- it measured ~12-17% on
        // Octane's pointer-chasing benchmarks (Richards, Crypto,
        // NavierStokes). Pair with `OSCARS_POISON_FREED=1`, which keeps swept
        // slots mapped so this check can name the dead type.
        #[cfg(all(feature = "std", debug_assertions))]
        {
            // SAFETY: header bytes remain readable after the value is dropped.
            let header = unsafe { &(*self.ptr.cast::<GcBox<()>>().as_ptr()).header };
            if header.alloc_id == ObjectId::FREED {
                panic!(
                    "[use-after-free] dereferenced a collected {}",
                    (header.vtable.type_name)()
                );
            }
        }
        // SAFETY: the referent is live for the whole window: a `Gc` cannot
        // escape its window and collection cannot occur inside one.
        unsafe { &(*self.ptr.as_ptr()).value }
    }
}

impl<T: ?Sized> AsRef<T> for Gc<'_, T> {
    #[inline]
    fn as_ref(&self) -> &T {
        self
    }
}

impl<T: core::fmt::Debug + ?Sized> core::fmt::Debug for Gc<'_, T> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        core::fmt::Debug::fmt(&**self, f)
    }
}

impl<T: core::fmt::Display + ?Sized> core::fmt::Display for Gc<'_, T> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        core::fmt::Display::fmt(&**self, f)
    }
}

// SAFETY: a `Gc` is exactly one edge.
unsafe impl<T: ?Sized> Trace for Gc<'_, T> {
    #[inline]
    fn trace(&self, tracer: &mut Tracer<'_>) {
        tracer.visit(self);
    }

    /// The target is finalized as its own object.
    #[inline]
    fn needs_finalize() -> bool {
        false
    }
}

impl<T: ?Sized> Finalize for Gc<'_, T> {
    fn custom() -> bool {
        false
    }
}
