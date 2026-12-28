//! The mutation window: allocation, rooting and weak handles.

use core::cell::{Cell, RefCell};
use core::marker::PhantomData;
use core::ptr::NonNull;

use rust_alloc::rc::Rc;
use rust_alloc::vec::Vec;

use super::gc::{self, GcBox};
use super::heap::{self, Heap};
use super::pacing::Allowance;
#[cfg(feature = "heap-stats")]
use super::stats;
use super::{
    AllocError, Ephemeron, Finalize, Gc, Mutator, PersistentRoot, PersistentWeak, Root, RootHandle,
    Rootable, Trace, TracedRef, Weak, weak,
};
use crate::collectors::traced::mark::EphemeronEntry;
use crate::collectors::traced::trace::{self, EdgeStack};
use crate::collectors::traced::weak_table::{ContextKey, Reserved, WeakKey, WeakTable};
use crate::collectors::traced::{HeapId, IdCounter, RootTable, Window, foreign_object};

/// A mutation window. Allocation and rooting happen through it.
///
/// Deliberately exposes no `collect`.
#[derive(Clone, Copy)]
pub struct MutationContext<'gc> {
    pub(super) heap: &'gc RefCell<Heap>,
    pub(super) roots: &'gc Rc<RefCell<RootTable>>,
    pub(super) ephemerons: &'gc RefCell<Vec<EphemeronEntry>>,
    pub(super) weaks: &'gc RefCell<WeakTable>,
    pub(super) next_alloc_id: &'gc IdCounter,
    pub(super) collect_requested: &'gc Cell<bool>,
    pub(super) allowance: &'gc Allowance,
    #[cfg(feature = "heap-stats")]
    pub(super) alloc_order: &'gc RefCell<stats::AllocOrder>,
    pub(crate) heap_id: HeapId,
    pub(super) _brand: PhantomData<fn(&'gc ()) -> &'gc ()>,
}

impl<'gc> MutationContext<'gc> {
    /// Allocates `value`, panicking on allocation failure.
    ///
    /// # Panics
    ///
    /// If the heap cannot allocate it. Use [`try_alloc`](Self::try_alloc) to
    /// handle that. Also inside a collection (from a finalizer or `Drop`).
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
    /// Inside a collection (from a finalizer or `Drop`).
    #[inline]
    pub fn try_alloc<T: Trace + Finalize>(&self, value: T) -> Result<Gc<'gc, T>, AllocError> {
        let alloc_id = self
            .next_alloc_id
            .try_claim()
            .ok_or(AllocError::OutOfMemory)?;
        let layout = core::alloc::Layout::new::<GcBox<T>>();
        // Built first: `GcBox::new` runs user code (`needs_finalize`), which
        // must not panic with a slot claimed and its header unwritten. The
        // box stays out of the heap borrow: dropped on failure, its `Drop`
        // may allocate.
        let boxed = GcBox::new(value, alloc_id);
        let (ptr, bytes) = self.with_heap(|heap| heap::alloc_layout(heap, layout))?;
        let ptr = ptr.cast::<GcBox<T>>();
        // SAFETY: freshly claimed, sized and aligned for a `GcBox<T>`.
        unsafe { ptr.write(boxed) };
        self.count_alloc(ptr.cast::<u8>(), layout.size(), bytes);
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

    /// Records an allocation of `_size` bytes at `_ptr`, occupying `bytes`,
    /// and asks for a collection once the allowance since the last one is
    /// used up. Serviced at the next safepoint, never here.
    #[inline]
    fn count_alloc(&self, _ptr: NonNull<u8>, _size: usize, bytes: usize) {
        #[cfg(feature = "heap-stats")]
        self.alloc_order.borrow_mut().record(_ptr, _size);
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

    /// Allocates a value that can refer to itself through a [`Weak`].
    ///
    /// `f` receives a weak reference to the allocation being built. It is
    /// deliberately **not** upgradeable during `f` — the value is not yet
    /// written — matching `Rc::new_cyclic`.
    ///
    /// Panic-safe: until the value is in place the object carries a no-op
    /// vtable, so if `f` panics the half-built allocation is swept without
    /// anything being traced or dropped, and its weak-table slot is given
    /// back.
    ///
    /// # Panics
    /// If the allocation fails.
    pub fn new_cyclic<T, F>(&self, f: F) -> Gc<'gc, T>
    where
        T: Trace + Finalize,
        F: FnOnce(Weak<'gc, T>) -> T,
    {
        let alloc_id = self.next_alloc_id.claim();

        // `MaybeUninit<T>` has `T`'s layout, so this claims exactly the slot
        // the finished `GcBox<T>` needs.
        let layout = core::alloc::Layout::new::<GcBox<T>>();
        let (raw, bytes) = self
            .with_heap(|heap| heap::alloc_layout(heap, layout))
            .expect("windowed: new_cyclic allocation failed");
        let raw = raw.cast::<GcBox<core::mem::MaybeUninit<T>>>();
        // SAFETY: freshly claimed, sized and aligned for a `GcBox<T>`.
        unsafe { raw.write(GcBox::new_uninit(alloc_id)) };
        self.count_alloc(raw.cast::<u8>(), layout.size(), bytes);

        // Reserved, so the weak reports dead until the value is written.
        let reserved = Reserved::new(self.weaks);
        let weak = Weak {
            key: ContextKey {
                key: reserved.key(),
                heap: self.heap_id,
            },
            _marker: PhantomData,
        };

        let value = f(weak);

        // SAFETY: the slot is ours and still uninitialised.
        unsafe {
            (*raw.as_ptr()).value.write(value);
            let header = &mut (*raw.as_ptr()).header;
            header.vtable = gc::vtable_of::<T>();
            header.needs_finalize = T::needs_finalize();
        }
        let typed = raw.cast::<GcBox<T>>();
        // SAFETY: initialised above.
        reserved.fill(
            unsafe { &(*typed.as_ptr()).header.weak_index },
            typed.cast::<u8>(),
        );
        Gc::from_ptr(typed)
    }

    /// Creates a window-scoped weak reference.
    ///
    /// # Panics
    ///
    /// If `gc` is an object of another context, which only two detached
    /// windows, both `'static`, can mix.
    #[inline]
    #[must_use]
    pub fn downgrade<T: ?Sized>(&self, gc: Gc<'gc, T>) -> Weak<'gc, T> {
        Weak {
            key: self.context_key(gc.erased()),
            _marker: PhantomData,
        }
    }

    /// The weak-table key of `ptr`'s object, claimed if needed.
    ///
    /// # Panics
    /// If `ptr` is not a live object of this context.
    fn weak_entry_for(&self, ptr: NonNull<u8>) -> WeakKey {
        self.check_owned(ptr);
        // SAFETY: `ptr` names a live object of this context.
        let header = unsafe { &(*ptr.cast::<GcBox<()>>().as_ptr()).header };
        self.weaks.borrow_mut().entry_for(&header.weak_index, ptr)
    }

    /// Panics unless `ptr` is a live object of this context's heap: a root
    /// or weak entry for another context's object would corrupt that
    /// context.
    fn check_owned(&self, ptr: NonNull<u8>) {
        if self.heap.borrow().live_slot_at(ptr.addr().get()).is_none() {
            foreign_object();
        }
    }

    /// Looks up a weak table entry. Never dereferences the heap.
    #[inline]
    pub(crate) fn weak_entry(&self, key: WeakKey) -> Option<NonNull<u8>> {
        self.weaks.borrow().get(key)
    }

    /// Creates a weak reference that outlives this window.
    ///
    /// Retains nothing; it names no lifetime, so it can be stored in an
    /// embedder's struct the way Boa holds a `WeakGc`.
    ///
    /// # Panics
    /// As [`downgrade`](Self::downgrade).
    #[inline]
    #[must_use]
    pub fn downgrade_persistent<F: Rootable>(
        &self,
        gc: Gc<'gc, F::Branded<'gc>>,
    ) -> PersistentWeak<F> {
        PersistentWeak::new(self.context_key(gc.erased()))
    }

    /// Allocates an ephemeron: `value` stays reachable only while `key` is
    /// reachable by some other path.
    ///
    /// The returned handle is an ordinary GC object, so the ephemeron itself
    /// must be kept reachable for the pair to matter.
    pub fn alloc_ephemeron<K: Trace + Finalize + ?Sized, V: Trace + Finalize>(
        &self,
        key: Gc<'gc, K>,
        value: V,
    ) -> Gc<'gc, Ephemeron<'gc, K, V>> {
        let eph = self.alloc(Ephemeron {
            key: self.downgrade(key),
            value: Some(value),
        });
        self.ephemerons.borrow_mut().push(EphemeronEntry {
            ptr: eph.erased(),
            id: eph.identity(),
            ops: weak::ops_for::<K, V>(),
        });
        eph
    }

    /// Roots `gc` as a [`Root`], typed by the handle and branded by this
    /// window.
    ///
    /// # Panics
    /// As [`downgrade`](Self::downgrade).
    pub fn root<T>(&self, gc: Gc<'gc, T>) -> Root<'gc, T> {
        Root::new(self.root_erased(gc))
    }

    /// Promotes a handle to a persistent root that outlives this window.
    ///
    /// # Panics
    /// As [`downgrade`](Self::downgrade).
    pub fn root_persistent<F: Rootable>(&self, gc: Gc<'gc, F::Branded<'gc>>) -> PersistentRoot<F> {
        PersistentRoot::new(self.root_erased(gc))
    }

    /// Promotes a handle to a type-erased root that outlives this window.
    ///
    /// # Panics
    /// As [`downgrade`](Self::downgrade).
    pub fn root_erased<T>(&self, gc: Gc<'gc, T>) -> RootHandle {
        self.check_owned(gc.erased());
        RootHandle::new(self.roots, self.heap_id, gc.erased())
    }

    /// Creates a [`TracedRef`] to `gc`'s object, for storing inside another
    /// heap object whose `Trace` reports it.
    ///
    /// # Panics
    /// As [`downgrade`](Self::downgrade).
    #[must_use]
    pub fn traced_ref<T>(&self, gc: Gc<'gc, T>) -> TracedRef<T> {
        TracedRef::new(self.context_key(gc.erased()))
    }

    /// [`weak_entry_for`](Self::weak_entry_for), with this context's id.
    fn context_key(&self, ptr: NonNull<u8>) -> ContextKey {
        ContextKey {
            key: self.weak_entry_for(ptr),
            heap: self.heap_id,
        }
    }

    /// The id of the context this window belongs to, as
    /// [`GcContext::heap_id`](super::GcContext::heap_id).
    #[inline]
    #[must_use]
    pub fn heap_id(&self) -> HeapId {
        self.heap_id
    }

    /// Detaches this window from its context's lifetime, for
    /// [`DetachedContext`](super::DetachedContext).
    ///
    /// # Safety
    ///
    /// The `GcContext` this window came from MUST outlive every use of the
    /// returned window and every `Gc` derived from it, and MUST NOT move
    /// (box it). Collection while this window is live MUST go through
    /// `collect_at_safepoint`, tracing every reachable handle.
    #[must_use]
    pub(crate) unsafe fn detach(self) -> MutationContext<'static> {
        // SAFETY: the caller's contract: the context outlives the returned
        // window and never moves.
        MutationContext {
            heap: unsafe { &*core::ptr::from_ref(self.heap) },
            roots: unsafe { &*core::ptr::from_ref(self.roots) },
            ephemerons: unsafe { &*core::ptr::from_ref(self.ephemerons) },
            weaks: unsafe { &*core::ptr::from_ref(self.weaks) },
            next_alloc_id: unsafe { &*core::ptr::from_ref(self.next_alloc_id) },
            collect_requested: unsafe { &*core::ptr::from_ref(self.collect_requested) },
            allowance: unsafe { &*core::ptr::from_ref(self.allowance) },
            #[cfg(feature = "heap-stats")]
            alloc_order: unsafe { &*core::ptr::from_ref(self.alloc_order) },
            heap_id: self.heap_id,
            _brand: core::marker::PhantomData,
        }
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

    #[inline]
    fn root_table(&self) -> &Rc<RefCell<RootTable>> {
        self.roots
    }

    #[inline]
    fn weak_entry(&self, key: WeakKey) -> Option<NonNull<u8>> {
        MutationContext::weak_entry(self, key)
    }

    #[inline]
    fn push_edges<T: Trace + ?Sized>(&self, value: &T, stack: &mut EdgeStack) {
        trace::push_edges(value, &self.weaks.borrow(), self.heap_id, stack);
    }
}

impl<'gc> Mutator<'gc> for MutationContext<'gc> {
    type Gc<T> = Gc<'gc, T>;
    type Root<T> = Root<'gc, T>;
}

/// The slow end of [`MutationContext::with_heap`]'s borrow check.
#[cold]
#[inline(never)]
fn heap_already_borrowed() -> ! {
    panic!(
        "windowed: allocation during a collection (in a finalizer or Drop) or while the heap \
         is borrowed"
    )
}
