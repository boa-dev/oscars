//! A Boa-shaped consumer written against the `windowed` collector.
//!
//! Contains no JavaScript. It reproduces, once each, the structural patterns
//! that make the Boa migration expensive, so an API change can be priced here
//! instead of across 200k LoC.

use oscars::collectors::windowed::{
    Finalize, Gc, GcContext, GcRefCell, MutationContext, PersistentRoot, Rootable, Trace, Tracer,
    field,
};

// ---------------------------------------------------------------------------
// Property storage - Boa's property map
// ---------------------------------------------------------------------------

#[derive(Default)]
pub struct PropMap<'gc> {
    entries: Vec<(String, MiniValue<'gc>)>,
}

impl<'gc> PropMap<'gc> {
    pub fn insert(&mut self, key: &str, value: MiniValue<'gc>) {
        match self.entries.iter_mut().find(|(k, _)| k == key) {
            Some(slot) => slot.1 = value,
            None => self.entries.push((key.to_string(), value)),
        }
    }

    pub fn get(&self, key: &str) -> MiniValue<'gc> {
        self.entries
            .iter()
            .find(|(k, _)| k == key)
            .map_or(MiniValue::Undefined, |(_, v)| v.clone())
    }
}

// SAFETY: visits every owned edge.
unsafe impl<'gc> Trace for PropMap<'gc> {
    fn trace(&self, tracer: &mut Tracer<'_>) {
        for (_, v) in &self.entries {
            v.trace(tracer);
        }
    }
}
impl Finalize for PropMap<'_> {}

// ---------------------------------------------------------------------------
// MiniValue - Boa's `JsValue`: an enum with Gc-bearing variants
// ---------------------------------------------------------------------------

#[derive(Clone, Default)]
pub enum MiniValue<'gc> {
    #[default]
    Undefined,
    Obj(MiniObject<'gc>),
}

impl<'gc> MiniValue<'gc> {
    pub fn as_obj(&self) -> Option<&MiniObject<'gc>> {
        match self {
            Self::Obj(o) => Some(o),
            _ => None,
        }
    }
}

// SAFETY: visits the single Gc-bearing variant.
unsafe impl<'gc> Trace for MiniValue<'gc> {
    fn trace(&self, tracer: &mut Tracer<'_>) {
        if let Self::Obj(o) = self {
            tracer.visit(&o.inner);
        }
    }
}
impl Finalize for MiniValue<'_> {}

// ---------------------------------------------------------------------------
// Native data + erasure - Boa's `NativeObject` / `ErasedObjectData`
// ---------------------------------------------------------------------------

pub trait MiniNative<'gc>: Trace + Finalize + 'gc {}

#[derive(Default)]
pub struct Erased;
// SAFETY: no edges.
unsafe impl Trace for Erased {
    fn trace(&self, _: &mut Tracer<'_>) {}
}
impl Finalize for Erased {}
impl<'gc> MiniNative<'gc> for Erased {}

#[derive(Default)]
pub struct Counter {
    pub ticks: std::cell::Cell<u32>,
}
// SAFETY: no edges.
unsafe impl Trace for Counter {
    fn trace(&self, _: &mut Tracer<'_>) {}
}
impl Finalize for Counter {}
impl<'gc> MiniNative<'gc> for Counter {}

/// Boa's `VTableObject<T>`: `repr(C)` so the common prefix stays readable
/// after the concrete `T` is erased.
#[repr(C)]
pub struct VTableObject<'gc, T: MiniNative<'gc>> {
    props: GcRefCell<PropMap<'gc>>,
    data: T,
}

// SAFETY: visits both fields.
unsafe impl<'gc, T: MiniNative<'gc>> Trace for VTableObject<'gc, T> {
    fn trace(&self, tracer: &mut Tracer<'_>) {
        self.props.trace(tracer);
        self.data.trace(tracer);
    }
}
impl<'gc, T: MiniNative<'gc>> Finalize for VTableObject<'gc, T> {}

// ---------------------------------------------------------------------------
// MiniObject - Boa's `JsObject<T = ErasedObjectData>`
//
// Note what is NOT here: no `'id` context brand. The window lifetime `'gc` is
// the only one, which is what removes the generic-arity churn.
// ---------------------------------------------------------------------------

pub struct MiniObject<'gc, T: MiniNative<'gc> = Erased> {
    inner: Gc<'gc, VTableObject<'gc, T>>,
}

impl<'gc, T: MiniNative<'gc>> Clone for MiniObject<'gc, T> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<'gc, T: MiniNative<'gc>> Copy for MiniObject<'gc, T> {}

impl<'gc, T: MiniNative<'gc>> MiniObject<'gc, T> {
    pub fn get(&self, key: &str) -> MiniValue<'gc> {
        self.inner.props.borrow().get(key)
    }
    /// Boa's barriered property store: one `write()` on the object, then
    /// the field's cell.
    pub fn set(&self, key: &str, value: MiniValue<'gc>) {
        field!(self.inner.write(), VTableObject, props)
            .borrow_mut()
            .insert(key, value);
    }
    pub fn ptr_eq(a: &Self, b: &Self) -> bool {
        Gc::ptr_eq(&a.inner, &b.inner)
    }
    pub fn data(&self) -> &T {
        &self.inner.data
    }

    /// Erases the concrete payload, as the engine does when storing objects
    /// in a homogeneous `JsValue`.
    pub fn erase(self) -> MiniObject<'gc, Erased> {
        // SAFETY: `VTableObject` is `repr(C)` with `props` first, so the
        // erased view reads the same prefix, and the collector keeps using
        // the concrete vtable recorded at allocation.
        MiniObject {
            inner: unsafe { self.inner.cast_unchecked::<VTableObject<'gc, Erased>>() },
        }
    }
}

impl<'gc> MiniObject<'gc, Erased> {
    /// Boa's `JsObject::downcast`.
    pub fn downcast<T: MiniNative<'gc>>(self) -> Option<MiniObject<'gc, T>> {
        self.inner
            .downcast::<VTableObject<'gc, T>>()
            .map(|inner| MiniObject { inner })
    }
}

/// Mirrors `JsObject::from_proto_and_data`.
pub fn alloc_object<'gc, T: MiniNative<'gc>>(
    mc: &MutationContext<'gc>,
    data: T,
) -> MiniObject<'gc, T> {
    MiniObject {
        inner: mc.alloc(VTableObject {
            props: Default::default(),
            data,
        }),
    }
}

/// The `Rootable` family for an erased object, so an erased object can be
/// rooted.
pub enum ErasedObjectFamily {}
impl Rootable for ErasedObjectFamily {
    type Branded<'gc> = VTableObject<'gc, Erased>;
}

pub fn root_object<'gc>(
    mc: &MutationContext<'gc>,
    obj: MiniObject<'gc, Erased>,
) -> PersistentRoot<ErasedObjectFamily> {
    mc.root_persistent::<ErasedObjectFamily>(obj.inner)
}

pub fn fetch_object<'gc>(
    root: &PersistentRoot<ErasedObjectFamily>,
    mc: &MutationContext<'gc>,
) -> MiniObject<'gc, Erased> {
    MiniObject {
        inner: root.fetch(mc),
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[test]
fn erasure_and_downcast_round_trip() {
    let ctx = GcContext::default();
    ctx.mutate(|mc| {
        let counter = alloc_object(&mc, Counter::default());
        counter.data().ticks.set(7);
        let erased = counter.erase();

        let back = erased
            .downcast::<Counter>()
            .expect("downcast to the original type must succeed");
        assert_eq!(back.data().ticks.get(), 7, "payload survived erasure");

        assert!(
            erased.downcast::<Erased>().is_none(),
            "wrong-type downcast must be rejected, not reinterpreted"
        );
    });
}

/// A realm/global cycle rooted across windows survives collections. Under
/// the branded collector this could not even be expressed: `Root<'id, T>`
/// named `'gc` and could not leave the window.
#[test]
fn object_graph_is_rooted_across_windows() {
    let mut ctx = GcContext::default();

    let root = ctx.mutate(|mc| {
        let realm = alloc_object(&mc, Erased).erase();
        let global = alloc_object(&mc, Erased).erase();
        realm.set("global", MiniValue::Obj(global));
        global.set("realm", MiniValue::Obj(realm));
        global.set("self", MiniValue::Obj(global));
        root_object(&mc, realm)
    });

    ctx.collect_compacting();
    ctx.collect_compacting();

    ctx.mutate(|mc| {
        let realm = fetch_object(&root, &mc);
        let global = *realm.get("global").as_obj().expect("edge survived");
        assert!(MiniObject::ptr_eq(
            global.get("realm").as_obj().unwrap(),
            &realm
        ));
    });
    assert_eq!(ctx.live_count(), 2, "realm + global retained by one root");
}

/// Unrooted engine objects, including cycles, are reclaimed.
#[test]
fn unrooted_object_graph_is_reclaimed() {
    let mut ctx = GcContext::default();
    ctx.mutate(|mc| {
        let a = alloc_object(&mc, Erased).erase();
        let b = alloc_object(&mc, Erased).erase();
        a.set("peer", MiniValue::Obj(b));
        b.set("peer", MiniValue::Obj(a));
    });
    assert_eq!(ctx.live_count(), 2);
    ctx.collect_compacting();
    assert_eq!(ctx.live_count(), 0, "unrooted cycle must not leak");
}

/// Reachability through a container field survives collection, and becomes
/// collectable when the root goes.
#[test]
fn reachability_through_containers() {
    let mut ctx = GcContext::default();
    let root = ctx.mutate(|mc| {
        let outer = alloc_object(&mc, Erased).erase();
        let inner = alloc_object(&mc, Erased).erase();
        outer.set("inner", MiniValue::Obj(inner));
        root_object(&mc, outer)
    });

    ctx.collect_compacting();
    assert_eq!(ctx.live_count(), 2, "inner reachable through outer");

    drop(root);
    ctx.collect_compacting();
    assert_eq!(ctx.live_count(), 0, "both collectable once the root goes");
}
