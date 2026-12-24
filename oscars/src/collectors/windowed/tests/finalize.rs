// `windowed`-only tests of finalization and `needs_finalize`.

use super::*;

/// A `Cow` finalizes the value it owns, and never one it borrows.
#[test]
fn cow_finalizes_only_an_owned_value() {
    static SHARED: Tracked = Tracked;
    take_field_finalizers();
    let mut ctx = GcContext::with_config(test_config());
    ctx.mutate(|mc| {
        let _ = mc.alloc(rust_alloc::borrow::Cow::<Tracked>::Owned(Tracked));
        let _ = mc.alloc(rust_alloc::borrow::Cow::Borrowed(&SHARED));
    });
    ctx.collect_compacting();
    assert_eq!(take_field_finalizers(), 1);
}

/// An object built by `new_cyclic` is finalized.
#[test]
fn new_cyclic_objects_keep_their_finalize_flag() {
    take_field_finalizers();
    let mut ctx = GcContext::with_config(test_config());
    ctx.mutate(|mc| {
        let _ = mc.new_cyclic(|_| Tracked);
    });
    ctx.collect_compacting();
    assert_eq!(take_field_finalizers(), 1);
}

/// What `needs_finalize` answers for leaves, handles, containers and
/// derived types.
#[test]
fn needs_finalize_follows_finalizers_and_fields() {
    #[derive(DTrace, DFinalize)]
    struct Plain<'gc> {
        n: u32,
        s: rust_alloc::string::String,
        edge: Option<Gc<'gc, Tracked>>,
        list: Vec<u8>,
        boxed: rust_alloc::boxed::Box<u64>,
        cell: GcRefCell<u32>,
    }
    #[derive(DTrace, DFinalize)]
    struct WithTracked {
        n: u32,
        inner: Option<rust_alloc::boxed::Box<Tracked>>,
    }
    /// Like Boa's `VTableObject<T: ?Sized>`.
    #[derive(DTrace, DFinalize)]
    struct MaybeUnsized<T: Trace + ?Sized> {
        tag: u32,
        value: GcRefCell<T>,
    }

    fn nf<T: Trace>() -> bool {
        T::needs_finalize()
    }

    assert!(!nf::<u32>());
    assert!(!nf::<rust_alloc::boxed::Box<str>>());
    assert!(!nf::<Plain<'static>>());
    assert!(!nf::<Gc<'static, Tracked>>());
    assert!(!nf::<Weak<'static, Tracked>>());
    assert!(!nf::<Rc<Tracked>>());
    assert!(!nf::<Ephemeron<'static, Leaf, u32>>());
    assert!(!nf::<MaybeUnsized<u32>>());

    assert!(nf::<Tracked>(), "a custom finalizer");
    assert!(nf::<Leaf>(), "a hand-written impl defaults to true");
    assert!(nf::<WithTracked>());
    assert!(nf::<Vec<Tracked>>());
    assert!(nf::<rust_alloc::boxed::Box<[Tracked]>>());
    assert!(nf::<GcRefCell<Tracked>>());
    assert!(nf::<(u32, Tracked)>());
    assert!(nf::<Ephemeron<'static, Leaf, Tracked>>());
    assert!(nf::<MaybeUnsized<Tracked>>());
}
