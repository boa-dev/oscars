//! Persistent roots that outlive a mutation window, and [`TracedRef`].
//!
//! A heap object's type names the window lifetime `'gc`, so a root naming it
//! directly could never leave the window.
//!
//! Two handle types register an entry in the context's root table:
//!
//! - [`PersistentRoot<F>`] names a `'static` *family* ([`Rootable`]) instead
//!   of a branded type, so it has no lifetime parameters at all and moves
//!   freely — into a struct field, across windows, into an embedder.
//! - [`RootHandle`] is the same registration with the type erased. Each
//!   collector's typed `Root<'gc, T>` (from `MutationContext::root`) wraps
//!   one, for an embedder in a detached window (Boa's rooted
//!   `JsObject<T>`); `Root::erase` gives it back.
//!
//! Both are owning: cloning registers a new entry, dropping removes it. The
//! table holds each object's current address, and relocation rewrites it, so
//! a rooted object may move. An entry can be [pinned](RootHandle::pin) while
//! the embedder holds a borrow into the object, so it stays put.
//!
//! A handle may outlive its `GcContext`: dropping it is then safe, and
//! reading through it panics.

use core::cell::RefCell;
use core::marker::PhantomData;
use core::ptr::NonNull;

use rust_alloc::rc::Rc;
use rust_alloc::vec::Vec;

use super::id::HeapId;
use super::trace::sealed::FromEdge;
use super::trace::{Finalize, GcPointer, Trace, Tracer};
use super::weak_table::ContextKey;

/// A collector's mutation window, as the shared handles take it: the
/// `MutationContext` of `windowed`. Sealed.
pub trait Mutator<'gc>: sealed::Window {
    /// The collector's handle, `Gc<'gc, T>`.
    type Gc<T>: GcPointer + FromEdge;
    /// The collector's typed root, `Root<'gc, T>`.
    type Root<T>: sealed::FromHandle;
}

pub(crate) mod sealed {
    use core::cell::RefCell;
    use core::ptr::NonNull;

    use rust_alloc::rc::Rc;

    use super::{HeapId, RootHandle, RootTable};
    use crate::collectors::traced::trace::{EdgeStack, Trace};
    use crate::collectors::traced::weak_table::WeakKey;

    /// What the shared handles read through a window.
    pub trait Window {
        /// The owning context's id.
        fn window_heap_id(&self) -> HeapId;

        /// The owning context's root table.
        fn root_table(&self) -> &Rc<RefCell<RootTable>>;

        /// The weak-table entry `key` names, or `None` once its object was
        /// collected. Never dereferences the heap.
        fn weak_entry(&self, key: WeakKey) -> Option<NonNull<u8>>;

        /// Pushes the edges `value` reports onto `stack`, which must belong
        /// to the owning context.
        fn push_edges<T: Trace + ?Sized>(&self, value: &T, stack: &mut EdgeStack);
    }

    /// A collector's typed root, built around a registration.
    pub trait FromHandle {
        /// Wraps `handle`, which must root an object of the root's type.
        fn from_handle(handle: RootHandle) -> Self;
    }
}

/// A lifetime-erased family of branded types.
///
/// Implement it on an uninhabited marker per rooted type:
///
/// ```
/// # use oscars::collectors::traced::{Rootable, Trace, Tracer, Finalize};
/// // Branded by its window, as anything holding a `Gc<'gc, _>` is.
/// struct Node<'gc> { children: Vec<Node<'gc>>, _window: core::marker::PhantomData<&'gc ()> }
/// # unsafe impl Trace for Node<'_> {
/// #     fn trace(&self, v: &mut Tracer<'_>) { self.children.trace(v) }
/// # }
/// # impl Finalize for Node<'_> {}
/// enum NodeFamily {}
/// impl Rootable for NodeFamily {
///     type Branded<'gc> = Node<'gc>;
/// }
/// ```
pub trait Rootable: 'static {
    /// The branded view of this family inside a window.
    type Branded<'gc>;
}

/// One registered root.
#[derive(Clone, Copy)]
struct RootEntry {
    /// The object's current address; relocation rewrites it.
    ptr: NonNull<u8>,
    /// Live [`RootPin`] guards on this entry. While non-zero, marking pins
    /// the object, so relocation leaves it where it is.
    pins: u32,
}

/// Registered roots. Indices are stable; vacancies are reused.
pub struct RootTable {
    entries: Vec<Option<RootEntry>>,
    vacant: Vec<usize>,
    /// Cleared by `GcContext::drop`. The table outlives its context while
    /// any handle does, but the addresses it holds no longer name objects.
    heap_alive: bool,
}

impl Default for RootTable {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            vacant: Vec::new(),
            heap_alive: true,
        }
    }
}

impl RootTable {
    pub(crate) fn insert(&mut self, ptr: NonNull<u8>) -> usize {
        let entry = Some(RootEntry { ptr, pins: 0 });
        match self.vacant.pop() {
            Some(i) => {
                self.entries[i] = entry;
                i
            }
            None => {
                self.entries.push(entry);
                self.entries.len() - 1
            }
        }
    }

    pub(crate) fn remove(&mut self, index: usize) {
        if let Some(slot) = self.entries.get_mut(index)
            && slot.take().is_some()
        {
            self.vacant.push(index);
        }
    }

    /// The entry a live handle owns.
    fn entry(&self, index: usize) -> &RootEntry {
        self.entries[index]
            .as_ref()
            .expect("live root handle must have a table entry")
    }

    /// [`entry`](Self::entry), mutably.
    fn entry_mut(&mut self, index: usize) -> &mut RootEntry {
        self.entries[index]
            .as_mut()
            .expect("live root handle must have a table entry")
    }

    /// Every registered address, with whether its entry is pinned.
    pub(crate) fn iter(&self) -> impl Iterator<Item = (NonNull<u8>, bool)> + '_ {
        self.entries
            .iter()
            .flatten()
            .map(|entry| (entry.ptr, entry.pins > 0))
    }

    pub(crate) fn len(&self) -> usize {
        self.entries.len() - self.vacant.len()
    }

    /// Entries with a live [`RootPin`].
    pub(crate) fn pinned_len(&self) -> usize {
        self.entries
            .iter()
            .flatten()
            .filter(|entry| entry.pins > 0)
            .count()
    }

    /// Retargets every entry whose object moved.
    pub(crate) fn relocate(&mut self, forward: impl Fn(NonNull<u8>) -> Option<NonNull<u8>>) {
        for entry in self.entries.iter_mut().flatten() {
            if let Some(new) = forward(entry.ptr) {
                entry.ptr = new;
            }
        }
    }

    /// Records that the owning context has destroyed every object.
    pub(crate) fn mark_heap_dropped(&mut self) {
        self.heap_alive = false;
    }
}

/// The slow end of [`RootHandle::get`]'s liveness check.
#[cold]
#[inline(never)]
fn heap_dropped() -> ! {
    panic!("root used after its GcContext was dropped")
}

/// The slow end of [`RootHandle::get_in`]'s ownership check.
#[cold]
#[inline(never)]
fn foreign_heap() -> ! {
    panic!("root used in a different GcContext")
}

/// The slow end of a window's check that a handle names one of its own
/// objects.
#[cold]
#[inline(never)]
pub(crate) fn foreign_object() -> ! {
    panic!(
        "handle to an object that is not live in this GcContext (another context's, or freed or moved)"
    )
}

/// A type-erased root: one root-table entry, owned.
///
/// Created by `MutationContext::root_erased`. Keeps its object alive across
/// collections and windows, and tracks it when relocation moves it.
/// [`get`](Self::get) returns the object's *current* address.
///
/// `Clone` registers a new entry for the same object and `Drop` removes
/// this one, so the object dies only after its last handle is dropped.
/// `!Send` and `!Sync`, like the context.
///
/// Dropping a handle after its context is safe. Reading through it
/// ([`get`](Self::get), [`get_in`](Self::get_in)) panics instead of
/// returning a dangling address.
#[must_use = "dropping a RootHandle unregisters it, making the object collectable"]
pub struct RootHandle {
    table: Rc<RefCell<RootTable>>,
    heap_id: HeapId,
    index: usize,
}

impl RootHandle {
    /// Registers `ptr` in `table`.
    pub(crate) fn new(table: &Rc<RefCell<RootTable>>, heap_id: HeapId, ptr: NonNull<u8>) -> Self {
        let index = table.borrow_mut().insert(ptr);
        Self {
            table: Rc::clone(table),
            heap_id,
            index,
        }
    }

    /// The object's current address, as `Gc::into_erased_raw` gives it.
    ///
    /// Valid until the next collection, which may move the object; call
    /// again afterwards. Needs no context, so it cannot check which context
    /// the caller has in mind: see [`get_in`](Self::get_in).
    ///
    /// # Panics
    ///
    /// If the owning `GcContext` has been dropped.
    #[inline]
    #[must_use]
    pub fn get(&self) -> NonNull<u8> {
        let table = self.table.borrow();
        if !table.heap_alive {
            heap_dropped();
        }
        table.entry(self.index).ptr
    }

    /// [`get`](Self::get), checking that `mc` belongs to the owning context.
    ///
    /// # Panics
    ///
    /// If `mc` belongs to a different context, or the owning context has
    /// been dropped.
    #[inline]
    #[must_use]
    pub fn get_in<'gc, M: Mutator<'gc>>(&self, mc: &M) -> NonNull<u8> {
        if self.heap_id != mc.window_heap_id() {
            foreign_heap();
        }
        self.get()
    }

    /// The id of the owning context, as `GcContext::heap_id`.
    #[inline]
    #[must_use]
    pub fn heap_id(&self) -> HeapId {
        self.heap_id
    }

    /// Pins this entry until the guard drops: every collection in the
    /// meantime marks the object pinned, so relocation does not move it.
    ///
    /// For a borrow into the object (`&T` from a cell) held while the
    /// embedder may collect. Guards nest; the entry stays pinned until the
    /// last one drops.
    #[inline]
    pub fn pin(&self) -> RootPin<'_> {
        let mut table = self.table.borrow_mut();
        let entry = table.entry_mut(self.index);
        entry.pins = entry.pins.checked_add(1).expect("root pin count overflow");
        RootPin { root: self }
    }

    /// Whether a [`RootPin`] on this entry is alive.
    #[cfg(test)]
    #[cfg_attr(
        feature = "immix",
        allow(dead_code, reason = "its tests need a moving heap")
    )]
    #[inline]
    #[must_use]
    pub(crate) fn is_pinned(&self) -> bool {
        self.table.borrow().entry(self.index).pins > 0
    }

    /// Registers `gc` in this handle's root table: a new root for another
    /// object of the same context, created without a window. For an
    /// embedder handle that returns a handle it reached through its own
    /// object (a prototype, a property value).
    ///
    /// # Safety
    ///
    /// `gc` must be a live object of the context that owns this handle.
    ///
    /// # Panics
    ///
    /// If the owning context has been dropped.
    pub unsafe fn root_in_same_context<P: GcPointer>(&self, gc: P) -> RootHandle {
        if !self.table.borrow().heap_alive {
            heap_dropped();
        }
        Self::new(&self.table, self.heap_id, gc.edge_ptr())
    }
}

impl Clone for RootHandle {
    /// Registers a new, unpinned entry for the same object. Reads no object,
    /// so it is allowed after the context has been dropped.
    fn clone(&self) -> Self {
        let ptr = self.table.borrow().entry(self.index).ptr;
        Self::new(&self.table, self.heap_id, ptr)
    }
}

impl Drop for RootHandle {
    fn drop(&mut self) {
        self.table.borrow_mut().remove(self.index);
    }
}

impl core::fmt::Debug for RootHandle {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("RootHandle")
            .field("heap_id", &self.heap_id)
            .field("index", &self.index)
            .finish()
    }
}

/// Keeps a root entry pinned; see [`RootHandle::pin`].
#[must_use = "the entry is unpinned as soon as the guard drops"]
pub struct RootPin<'a> {
    root: &'a RootHandle,
}

impl Drop for RootPin<'_> {
    fn drop(&mut self) {
        self.root.table.borrow_mut().entry_mut(self.root.index).pins -= 1;
    }
}

impl core::fmt::Debug for RootPin<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("RootPin").field("root", self.root).finish()
    }
}

/// A root that keeps its referent alive across collections and windows.
///
/// A [`RootHandle`] typed by a [`Rootable`] family. Owning and affine:
/// dropping it unregisters the root. Cloning registers an independent root
/// for the same object, so the object dies only when the last
/// `PersistentRoot` to it is dropped.
#[must_use = "dropping a PersistentRoot unregisters it, making the object collectable"]
pub struct PersistentRoot<F: Rootable> {
    handle: RootHandle,
    _marker: PhantomData<F>,
}

impl<F: Rootable> PersistentRoot<F> {
    pub(crate) fn new(handle: RootHandle) -> Self {
        Self {
            handle,
            _marker: PhantomData,
        }
    }

    /// Re-enters this root into a window of the owning context.
    ///
    /// # Panics
    ///
    /// If `mc` belongs to a different context. The brand cannot catch this at
    /// compile time once roots are lifetime-erased, so it is checked here —
    /// the same contract as `gc_arena::DynamicRoot`.
    #[inline]
    pub fn fetch<'gc, M: Mutator<'gc>>(&self, mc: &M) -> M::Gc<F::Branded<'gc>> {
        // SAFETY: the root keeps its object alive, the object is an
        // `F::Branded`, and `get_in` checked that `mc` is its context's.
        unsafe { FromEdge::from_edge_ptr(self.handle.get_in(mc)) }
    }

    /// The untyped registration behind this root.
    #[inline]
    pub fn as_handle(&self) -> &RootHandle {
        &self.handle
    }

    /// Forgets the type, keeping the registration.
    #[inline]
    pub fn into_handle(self) -> RootHandle {
        self.handle
    }
}

impl<F: Rootable> Clone for PersistentRoot<F> {
    fn clone(&self) -> Self {
        Self::new(self.handle.clone())
    }
}

impl<F: Rootable> core::fmt::Debug for PersistentRoot<F> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("PersistentRoot")
            .field("heap_id", &self.handle.heap_id)
            .field("index", &self.handle.index)
            .finish()
    }
}

/// A strong reference to a `T` stored *inside* a heap object, held as a
/// weak-table key.
///
/// The building block for an embedder's `Traced<T>`: a handle that may live
/// in class data or closure captures without being a root, so a cycle
/// through it is still collected.
///
/// - **Strong when traced.** Its [`Trace`] impl reports the referent through
///   [`Tracer::visit_traced`], which marks it like any edge. An owner that
///   is reachable keeps the referent alive.
/// - **Relocated by the table.** Relocation rewrites the weak table, so the
///   owner has nothing to rewrite: it is [relocatable](Trace::is_relocatable)
///   and never pins its referent.
/// - **Checked, not trusted.** A `TracedRef` that nothing traces (one held
///   in a Rust local, or in an owner that died) is not a root. Its referent
///   may be collected; the entry's generation then changes, and
///   [`get_in`](Self::get_in) returns `None` instead of a dangling handle.
pub struct TracedRef<T> {
    key: ContextKey,
    _marker: PhantomData<fn() -> T>,
}

impl<T> TracedRef<T> {
    #[inline]
    pub(crate) fn new(key: ContextKey) -> Self {
        Self {
            key,
            _marker: PhantomData,
        }
    }

    /// The referent, or `None` if it was collected.
    ///
    /// Valid until the next collection, which may move the object.
    ///
    /// # Panics
    ///
    /// If `mc` belongs to a different context.
    #[inline]
    #[must_use]
    pub fn get_in<'gc, M: Mutator<'gc>>(&self, mc: &M) -> Option<M::Gc<T>> {
        self.key
            .get_in(mc, "TracedRef")
            // SAFETY: the entry names a live `T` (`traced_ref` typed it), and
            // `get_in` checked that `mc` is its context's window.
            .map(|ptr| unsafe { FromEdge::from_edge_ptr(ptr) })
    }

    /// Roots the referent, or `None` if it was collected.
    ///
    /// # Panics
    ///
    /// If `mc` belongs to a different context.
    #[inline]
    pub fn root<'gc, M: Mutator<'gc>>(&self, mc: &M) -> Option<M::Root<T>> {
        self.key.get_in(mc, "TracedRef").map(|ptr| {
            sealed::FromHandle::from_handle(RootHandle::new(mc.root_table(), self.key.heap, ptr))
        })
    }

    /// The id of the owning context, as `GcContext::heap_id`.
    #[inline]
    #[must_use]
    pub fn heap_id(&self) -> HeapId {
        self.key.heap
    }

    #[inline]
    pub(crate) fn key(&self) -> ContextKey {
        self.key
    }
}

impl<T> Clone for TracedRef<T> {
    #[inline]
    fn clone(&self) -> Self {
        *self
    }
}

impl<T> Copy for TracedRef<T> {}

impl<T> PartialEq for TracedRef<T> {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key
    }
}

impl<T> Eq for TracedRef<T> {}

impl<T> core::fmt::Debug for TracedRef<T> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_tuple("TracedRef").field(&self.key).finish()
    }
}

// SAFETY: the referent is reported through `visit_traced`, which marks it.
// The edge lives in the weak table, which relocation rewrites itself, so
// `relocate` has nothing to do and the referent is never pinned.
unsafe impl<T> Trace for TracedRef<T> {
    #[inline]
    fn trace(&self, tracer: &mut Tracer<'_>) {
        tracer.visit_traced(self);
    }

    #[inline]
    fn is_relocatable(&self) -> bool {
        true
    }

    #[inline]
    fn needs_finalize() -> bool {
        false
    }
}

impl<T> Finalize for TracedRef<T> {
    fn custom() -> bool {
        false
    }
}
