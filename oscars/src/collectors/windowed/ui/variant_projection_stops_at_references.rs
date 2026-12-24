// `variant!` cannot cross a reference either: the referent may live in
// another object.
use oscars::windowed::{Finalize, GcContext, GcRefCell, Trace, Write, variant};

#[derive(Trace, Finalize)]
enum Kind {
    #[allow(dead_code)]
    Empty,
    Slots(GcRefCell<Vec<u32>>),
}

fn main() {
    let ctx = GcContext::default();
    ctx.mutate(|mc| {
        let kind = mc.alloc(Kind::Slots(GcRefCell::new(Vec::new())));
        let mut by_ref: &Kind = &kind;
        let through_ref = Write::from_mut(&mut by_ref);
        let slots = variant!(through_ref, Kind::Slots); // ERROR: behind a reference
        slots.unwrap().borrow_mut().push(1);
    });
}
