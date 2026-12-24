//! Just your average garabage collector experimentation playground.
//!
//! Things that may be contained here in: allocators, garbage collectors, memory
//! management primitives.

#![cfg_attr(not(any(test, feature = "std")), no_std)]

extern crate self as oscars;

extern crate alloc as rust_alloc;

#[cfg(feature = "mark_sweep")]
pub mod mark_sweep {
    pub use crate::collectors::mark_sweep::*;

    #[cfg(feature = "mark_sweep")]
    pub use oscars_derive::{Finalize, Trace};
}

#[cfg(feature = "mark_sweep2")]
pub mod mark_sweep2 {
    pub use crate::collectors::mark_sweep_arena2::*;
}

#[cfg(feature = "mark_sweep")]
pub use crate::collectors::mark_sweep::Collector;

#[cfg(feature = "null_collector")]
pub mod null_collector {
    pub use crate::collectors::null_collector::*;
}

#[cfg(feature = "windowed")]
pub mod windowed {
    pub use crate::collectors::windowed::*;

    // `RelocatingTrace` is renamed on re-export so call sites write
    // `#[derive(Trace, Finalize)]`; it stays distinct from `mark_sweep`'s
    // derive, which has a different `Trace` signature.
    pub use oscars_derive::{Finalize, RelocatingTrace as Trace};
}

pub mod alloc;
pub mod collectors;
