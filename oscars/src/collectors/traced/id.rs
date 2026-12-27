//! The two ids a handle carries: which context ([`HeapId`]) and which
//! allocation in it ([`ObjectId`]).

use core::num::NonZeroU64;

/// A context's id, unique per process.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct HeapId(NonZeroU64);

/// An allocation's identity: unique per allocation in its context, never
/// reused.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct ObjectId(u64);
