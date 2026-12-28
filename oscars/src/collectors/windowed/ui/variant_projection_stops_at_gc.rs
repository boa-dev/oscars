// `variant!` projects only onto variants stored in the object whose
// barrier ran: it cannot cross a `Gc`, another object with its own barrier.
use oscars::windowed::{Finalize, Gc, GcContext, GcRefCell, Trace, field, variant};

#[derive(Trace, Finalize)]
enum Kind {
    #[allow(dead_code)]
    Empty,
    Slots(GcRefCell<Vec<u32>>),
}

#[derive(Trace, Finalize)]
struct Outer<'gc> {
    kind: Gc<'gc, Kind>,
}

fn main() {
    let ctx = GcContext::default();
    ctx.mutate(|mc| {
        let kind = mc.alloc(Kind::Slots(GcRefCell::new(Vec::new())));
        let outer = mc.alloc(Outer { kind });
        let through_gc = field!(outer.write(), Outer, kind);
        let slots = variant!(through_gc, Kind::Slots); // ERROR: a `Gc`, not a `Kind`
        slots.unwrap().borrow_mut().push(1);
    });
}
