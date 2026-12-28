//! The mutation window: allocation and rooting.

use core::cell::{Cell, RefCell};
use core::marker::PhantomData;
use core::ptr::NonNull;

use rust_alloc::rc::Rc;

use super::gc::GcBox;
use super::heap::{self, Heap};
use super::pacing::Allowance;
use super::{AllocError, Finalize, Gc, Mutator, PersistentRoot, Root, RootHandle, Rootable, Trace};
use crate::collectors::traced::{HeapId, IdCounter, RootTable, Window, foreign_object};

/// A mutation window. Allocation and rooting happen through it.
///
/// Deliberately exposes no `collect`.
#[derive(Clone, Copy)]
pub struct MutationContext<'gc> {
    pub(super) heap: &'gc RefCell<Heap>,
    pub(super) roots: &'gc Rc<RefCell<RootTable>>,
    pub(super) next_alloc_id: &'gc IdCounter,
    pub(super) collect_requested: &'gc Cell<bool>,
    pub(super) allowance: &'gc Allowance,
    pub(crate) heap_id: HeapId,
    pub(super) _brand: PhantomData<fn(&'gc ()) -> &'gc ()>,
}

impl<'gc> MutationContext<'gc> {
    /// Allocates `value`, panicking on allocation failure.
    ///
    /// # Panics
    ///
    /// If the heap cannot allocate it. Use [`try_alloc`](Self::try_alloc) to
    /// handle that. Also inside a collection (from a `Drop`).
    #[inline]
    pub fn alloc<T: Trace + Finalize>(&self, value: T) -> Gc<'gc, T> {
        self.try_alloc(value).expect("windowed: allocation failed")
    }

    /// Allocates `value`. Running out of memory aborts the process, as the
    /// standard collections do; it is not an [`AllocError`].
    ///
    /// # Errors
    ///
    /// [`AllocError::OutOfMemory`] once the context has used up its
    /// allocation ids, [`AllocError::TooLarge`] if the heap cannot place a
    /// value of this layout. `value` is dropped before this returns.
    ///
    /// # Panics
    ///
    /// Inside a collection (from a `Drop`).
    #[inline]
    pub fn try_alloc<T: Trace + Finalize>(&self, value: T) -> Result<Gc<'gc, T>, AllocError> {
        let alloc_id = self
            .next_alloc_id
            .try_claim()
            .ok_or(AllocError::OutOfMemory)?;
        let layout = core::alloc::Layout::new::<GcBox<T>>();
        // Built first, out of the heap borrow: dropped on failure, its `Drop`
        // may allocate.
        let boxed = GcBox::new(value, alloc_id);
        let (ptr, bytes) = self.with_heap(|heap| heap::alloc_layout(heap, layout))?;
        let ptr = ptr.cast::<GcBox<T>>();
        // SAFETY: freshly claimed, sized and aligned for a `GcBox<T>`.
        unsafe { ptr.write(boxed) };
        self.count_alloc(bytes);
        Ok(Gc::from_ptr(ptr))
    }

    /// Runs `f`, allocator code, on the heap, borrowed: a value dropped
    /// inside `f` could reach this context again.
    #[inline(always)]
    fn with_heap<R>(&self, f: impl FnOnce(&mut Heap) -> R) -> R {
        let Ok(mut heap) = self.heap.try_borrow_mut() else {
            heap_already_borrowed()
        };
        f(&mut heap)
    }

    /// Records an allocation occupying `bytes`, and asks for a collection
    /// once the allowance since the last one is used up. Serviced at the
    /// next safepoint, never here.
    #[inline]
    fn count_alloc(&self, bytes: usize) {
        if self.allowance.charge(bytes) {
            self.collect_requested.set(true);
        }
    }

    /// Requests a collection at the owning context's next safepoint.
    ///
    /// Collection cannot happen inside a window — that invariant is what
    /// makes every `Gc` live for the whole window — so this records the
    /// request instead.
    pub fn request_collect(&self) {
        self.collect_requested.set(true);
    }

    /// Whether a collection is pending.
    #[must_use]
    pub fn collect_requested(&self) -> bool {
        self.collect_requested.get()
    }

    /// Panics unless `ptr` is a live object of this context's heap: a root
    /// for another context's object would corrupt that context.
    fn check_owned(&self, ptr: NonNull<u8>) {
        if self.heap.borrow().live_slot_at(ptr.addr().get()).is_none() {
            foreign_object();
        }
    }

    /// Roots `gc` as a [`Root`], typed by the handle and branded by this
    /// window.
    ///
    /// # Panics
    /// If `gc` is an object of another context.
    pub fn root<T>(&self, gc: Gc<'gc, T>) -> Root<'gc, T> {
        Root::new(self.root_erased(gc))
    }

    /// Promotes a handle to a persistent root that outlives this window.
    ///
    /// # Panics
    /// As [`root`](Self::root).
    pub fn root_persistent<F: Rootable>(&self, gc: Gc<'gc, F::Branded<'gc>>) -> PersistentRoot<F> {
        PersistentRoot::new(self.root_erased(gc))
    }

    /// Promotes a handle to a type-erased root that outlives this window.
    ///
    /// # Panics
    /// As [`root`](Self::root).
    pub fn root_erased<T>(&self, gc: Gc<'gc, T>) -> RootHandle {
        self.check_owned(gc.erased());
        RootHandle::new(self.roots, self.heap_id, gc.erased())
    }

    /// The id of the context this window belongs to, as
    /// [`GcContext::heap_id`](super::GcContext::heap_id).
    #[inline]
    #[must_use]
    pub fn heap_id(&self) -> HeapId {
        self.heap_id
    }

    /// Live object count, for tests.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn live_count(&self) -> usize {
        super::live_objects(&self.heap.borrow()).count()
    }
}

impl core::fmt::Debug for MutationContext<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("MutationContext")
            .field("heap_id", &self.heap_id)
            .finish()
    }
}

impl Window for MutationContext<'_> {
    #[inline]
    fn window_heap_id(&self) -> HeapId {
        self.heap_id
    }
}

impl<'gc> Mutator<'gc> for MutationContext<'gc> {
    type Gc<T> = Gc<'gc, T>;
}

/// The slow end of [`MutationContext::with_heap`]'s borrow check.
#[cold]
#[inline(never)]
fn heap_already_borrowed() -> ! {
    panic!("windowed: allocation during a collection (in a Drop) or while the heap is borrowed")
}
