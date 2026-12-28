// `unbox` projects only onto a box the object owns: it cannot cross a
// `Gc`, another object with its own barrier.
use oscars::windowed::{Finalize, Gc, GcContext, GcRefCell, Trace, field};

#[derive(Trace, Finalize)]
struct Outer<'gc> {
    inner: Gc<'gc, Box<GcRefCell<Vec<u32>>>>,
}

fn main() {
    let ctx = GcContext::default();
    ctx.mutate(|mc| {
        let inner = mc.alloc(Box::new(GcRefCell::new(Vec::new())));
        let outer = mc.alloc(Outer { inner });
        let through_gc = field!(outer.write(), Outer, inner);
        through_gc.unbox().borrow_mut().push(1); // ERROR: a `Gc`, not a `Box`
    });
}
