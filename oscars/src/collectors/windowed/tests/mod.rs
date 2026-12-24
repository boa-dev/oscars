use super::GcRefCell;
use super::weak_map::{WeakMap, WeakSet};
use super::*;
use crate::collectors::config::test_config;
use crate::collectors::traced::trace::OpaqueWords;
use core::cell::Cell;
use oscars::windowed::{Finalize as DFinalize, Trace as DTrace};
use rust_alloc::rc::Rc;
use rust_alloc::vec::Vec;

mod basics;
#[cfg(not(feature = "immix"))] // needs a moving heap
mod compaction;
mod finalize;
mod pacing;

include!("../../shared_tests/fixtures.rs");

/// Alone: another collector's same-named types change the expected errors.
#[test]
#[cfg(not(any(
    miri,
    feature = "mark_sweep_branded",
    feature = "null_collector_branded"
)))]
fn ui() {
    let t = trybuild::TestCases::new();
    t.compile_fail("src/collectors/windowed/ui/*.rs");
}

// ---- hooks the shared tests call ------------------------------------------

/// Bytes `f`'s allocations are charged on this heap backend, in a fresh
/// context.
fn charge_of(f: impl for<'gc> FnOnce(MutationContext<'gc>)) -> usize {
    let ctx = GcContext::with_config(test_config());
    ctx.mutate(f);
    ctx.allowance.charged()
}

/// Bytes one [`Leaf`] is charged.
fn leaf_bytes() -> usize {
    charge_of(|mc| {
        let _ = mc.alloc(Leaf(0));
    })
}

#[cfg(not(feature = "immix"))]
fn assert_evacuated_around_pins(ctx: &GcContext) {
    let report = ctx.compactions();
    assert!(
        report.moved > 0 && report.kept_by_pins > 0,
        "precondition: compaction moved objects and kept pools for their pins: {report:?}"
    );
}

/// `immix` never moves: on it a pin test checks only that its targets
/// stay alive.
#[cfg(feature = "immix")]
fn assert_evacuated_around_pins(_: &GcContext) {}

/// The tests both collectors share, from `collectors/shared_tests/`.
mod shared {
    use super::*;

    mod basics {
        include!("../../shared_tests/basics.rs");
    }
    #[cfg(not(feature = "immix"))] // needs a moving heap
    mod compaction {
        include!("../../shared_tests/compaction.rs");
    }
    mod finalize {
        include!("../../shared_tests/finalize.rs");
    }
    mod pinning {
        include!("../../shared_tests/pinning.rs");
    }
    mod rooted {
        include!("../../shared_tests/rooted.rs");
    }
    mod weak {
        include!("../../shared_tests/weak.rs");
    }
}
