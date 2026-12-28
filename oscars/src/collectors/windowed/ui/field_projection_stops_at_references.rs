// `field!` cannot cross a reference either: the referent may live in
// another object.
use oscars::windowed::{Finalize, GcContext, GcRefCell, Trace, Write, field};

#[derive(Trace, Finalize)]
struct Inner {
    slots: GcRefCell<Vec<u32>>,
}

fn main() {
    let ctx = GcContext::default();
    ctx.mutate(|mc| {
        let inner = mc.alloc(Inner {
            slots: GcRefCell::new(Vec::new()),
        });
        let mut by_ref: &Inner = &inner;
        let through_ref = Write::from_mut(&mut by_ref);
        field!(through_ref, Inner, slots).borrow_mut().push(1); // ERROR: behind a reference
    });
}
