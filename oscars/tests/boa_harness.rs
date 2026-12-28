//! Boa integration harness, targeting `collectors::windowed`.
//!
//! Modules:
//!
//! - `contract`: the build-level contract between `oscars` and `boa_gc`.
//! - `census`: an escape-hatch ratchet over the boa checkout; ignored,
//!   run by `mise harness:report`.
//! - `mini_engine`: a Boa-shaped consumer: erased objects, downcast,
//!   realm cycle, cross-window rooting.
//! - `rooting`: the rooting model: explicit `PersistentRoot` only, no
//!   reference counting and no root inference.
//!
//! Run: `mise run harness`, or
//! `cargo test --features windowed --test boa_harness`.
//!
//! The target declares `required-features = ["windowed"]`, so a plain
//! `cargo test` skips building it rather than reporting a vacuous
//! "ok. 0 passed" — which is how this harness hid itself while it was
//! still gated on `mark_sweep_branded`.

#![cfg(feature = "windowed")]

mod boa_harness {
    pub mod census;
    pub mod contract;
    pub mod mini_engine;
    pub mod rooting;
}
