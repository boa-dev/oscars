//! [`Root`], a root typed by the handle it was made from.

use core::marker::PhantomData;

use super::Gc;
use super::mutation::MutationContext;
use crate::collectors::traced::RootHandle;
use crate::collectors::traced::trace::sealed::FromEdge;

/// A typed root: one root-table entry for a `T`, owned.
///
/// Built by [`MutationContext::root`] from a `Gc<T>`, so the type is the
/// handle's; only the `unsafe` [`cast`](Self::cast) changes it. Keeps its
/// object alive across collections.
/// `Clone` registers another entry and `Drop` removes this one.
///
/// Branded by the window it was made in. A root from a
/// [`GcContext::mutate`](super::GcContext::mutate) window cannot leave it,
/// so no handle it gives out is live at a safe collection, which needs
/// `&mut GcContext`.
#[must_use = "dropping a Root unregisters it, making the object collectable"]
pub struct Root<'gc, T> {
    handle: RootHandle,
    _marker: PhantomData<Gc<'gc, T>>,
}

impl<'gc, T> Root<'gc, T> {
    pub(super) fn new(handle: RootHandle) -> Self {
        Self {
            handle,
            _marker: PhantomData,
        }
    }

    /// The object, as a handle that lives no longer than this borrow.
    ///
    /// Valid until the next collection, which may move the object; call
    /// again afterwards. Takes no context, so it cannot check which one the
    /// caller has in mind: see [`get_in`](Self::get_in).
    ///
    /// # Panics
    ///
    /// If the owning `GcContext` has been dropped.
    #[inline]
    #[must_use]
    pub fn get(&self) -> Gc<'_, T> {
        // SAFETY: the entry roots a `T` (only `MutationContext::root` and
        // `cast` build a `Root`), alive while `self` is.
        unsafe { Gc::from_edge_ptr(self.handle.get()) }
    }

    /// The object, as a handle of `mc`'s window, checking that `mc`
    /// belongs to the owning context.
    ///
    /// Valid until the next collection, as every handle of that window is.
    ///
    /// # Panics
    ///
    /// If `mc` belongs to a different context, or the owning context has
    /// been dropped.
    #[inline]
    #[must_use]
    pub fn get_in(&self, mc: &MutationContext<'gc>) -> Gc<'gc, T> {
        // SAFETY: as in `get`; `'gc` is the window the root was made in.
        unsafe { Gc::from_edge_ptr(self.handle.get_in(mc)) }
    }

    /// Roots `gc`, an object reached through this root's object, in the
    /// same context, without a window. The type is `gc`'s.
    ///
    /// # Safety
    ///
    /// `gc` must be a live object of the context that owns this root.
    ///
    /// # Panics
    ///
    /// If the owning context has been dropped.
    pub unsafe fn root_in_same_context<U>(&self, gc: Gc<'gc, U>) -> Root<'gc, U> {
        // SAFETY: the caller's contract.
        Root::new(unsafe { self.handle.root_in_same_context(gc) })
    }

    /// Retypes the root.
    ///
    /// # Safety
    ///
    /// The object must be a valid `U`.
    pub unsafe fn cast<U>(self) -> Root<'gc, U> {
        Root::new(self.handle)
    }

    /// Forgets the type, keeping the registration.
    pub fn erase(self) -> RootHandle {
        self.handle
    }

    /// The untyped registration: the context's id.
    pub fn as_handle(&self) -> &RootHandle {
        &self.handle
    }
}

impl<T> Clone for Root<'_, T> {
    fn clone(&self) -> Self {
        Self::new(self.handle.clone())
    }
}

impl<T> core::fmt::Debug for Root<'_, T> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_tuple("Root").field(&self.handle).finish()
    }
}
