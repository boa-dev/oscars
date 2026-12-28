//! The tracing core of `windowed`: the [`Trace`] contract,
//! the [`Tracer`] and [`Relocator`] handed to it, `Trace` for the standard
//! containers, the cells and their write proof [`Write`], the root table
//! with its handles, and the mark sink.
//!
//! The collector keeps its own header, heap, `Gc`, weak references and
//! collection, and re-exports these items as `windowed::Trace` and so on.
//! The collector's header is its own; marking reaches it through
//! `MarkBits`.

mod barrier;
mod cell;
mod id;
mod impls;
pub(crate) mod mark;
mod root;
pub(crate) mod trace;
pub(crate) mod unwind;
pub(crate) mod verify;
pub(crate) mod weak_table;

pub use crate::{field, unsize, variant};
pub use barrier::Write;
pub use cell::{GcCell, GcRef, GcRefCell, GcRefMut};
pub use id::{HeapId, ObjectId};
#[cfg(feature = "scan-stats")]
pub use mark::ScanStats;
pub use root::{Mutator, PersistentRoot, RootHandle, RootPin, Rootable, TracedRef};
pub use trace::{EdgeStack, Finalize, GcPointer, Relocator, Trace, Tracer};

pub(crate) use id::IdCounter;
pub(crate) use root::sealed::{FromHandle, Window};
pub(crate) use root::{RootTable, foreign_object};

/// Coerces a `Gc<'gc, T>` to a `Gc<'gc, U>` for an unsized `U`, such as a
/// trait object: `unsize!(gc => dyn Trait)`.
///
/// The coercion is the compiler's, so it compiles only where `T` unsizes to
/// `U`, and needs no `unsafe`. Works with either collector's `Gc`.
///
/// ```
/// # #[cfg(feature = "windowed")] {
/// use oscars::windowed::{Finalize, Gc, GcContext, Trace, unsize};
///
/// trait Shape {
///     fn area(&self) -> u32;
/// }
///
/// #[derive(Trace, Finalize)]
/// struct Square(u32);
///
/// impl Shape for Square {
///     fn area(&self) -> u32 {
///         self.0 * self.0
///     }
/// }
///
/// let ctx = GcContext::default();
/// ctx.mutate(|mc| {
///     let shape: Gc<'_, dyn Shape> = unsize!(mc.alloc(Square(3)) => dyn Shape);
///     assert_eq!(shape.area(), 9);
/// });
/// # }
/// ```
#[macro_export]
macro_rules! unsize {
    ($gc:expr => $target:ty) => {{
        let gc = $gc;
        // SAFETY: the closure returns its argument, so it compiles only as an
        // unsizing coercion of that pointer. The call is qualified, so it
        // reaches the collectors' sealed impls and no other `__unsize`.
        unsafe { <_ as $crate::collectors::traced::Unsize<$target>>::__unsize(gc, |ptr| ptr) }
    }};
}

/// The coercion behind [`unsize!`], implemented by each collector's `Gc`
/// and sealed.
#[doc(hidden)]
pub trait Unsize<U: ?Sized>: unsize_sealed::Sealed {
    /// The handle's pointer, which `coerce` takes.
    type From;
    /// The same pointer to a `U`, which `coerce` returns.
    type To;
    /// The handle to a `U`.
    type Output;

    /// # Safety
    /// `coerce` must return its argument, unsized: the same address and
    /// provenance, with metadata valid for the object.
    unsafe fn __unsize(self, coerce: fn(Self::From) -> Self::To) -> Self::Output;
}

pub(crate) mod unsize_sealed {
    /// Keeps [`Unsize`](super::Unsize) to the collectors' `Gc`s.
    pub trait Sealed {}
}
