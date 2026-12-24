// `field!` projects only onto fields stored in the object whose barrier
// ran: it cannot cross a `Gc`, another object with its own barrier.
use oscars::windowed::{Finalize, Gc, GcContext, GcRefCell, Trace, field};

#[derive(Trace, Finalize)]
struct Inner {
    slots: GcRefCell<Vec<u32>>,
}

#[derive(Trace, Finalize)]
struct Outer<'gc> {
    inner: Gc<'gc, Inner>,
}

fn main() {
    let ctx = GcContext::default();
    ctx.mutate(|mc| {
        let inner = mc.alloc(Inner {
            slots: GcRefCell::new(Vec::new()),
        });
        let outer = mc.alloc(Outer { inner });
        let through_gc = field!(outer.write(), Outer, inner);
        field!(through_gc, Inner, slots).borrow_mut().push(1); // ERROR: a `Gc`, not an `Inner`
    });
}
