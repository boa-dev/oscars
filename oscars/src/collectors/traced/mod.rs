//! The tracing core of `windowed`: the [`Trace`] contract,
//! the [`Tracer`] handed to it, `Trace` for the standard
//! containers, and the cells and their write proof [`Write`].
//!
//! The collector keeps its own header, heap, `Gc` and
//! collection, and re-exports these items as `windowed::Trace` and so on.

mod barrier;
mod cell;
mod id;
mod impls;
pub(crate) mod trace;

pub use crate::{field, variant};
pub use barrier::Write;
pub use cell::{GcCell, GcRef, GcRefCell, GcRefMut};
pub use id::{HeapId, ObjectId};
pub use trace::{Finalize, GcPointer, Trace, Tracer};
