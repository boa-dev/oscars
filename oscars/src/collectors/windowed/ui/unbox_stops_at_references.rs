// `unbox` cannot cross a reference either: the referent may live in
// another object.
use oscars::windowed::{GcContext, GcRefCell, Write};

fn main() {
    let ctx = GcContext::default();
    ctx.mutate(|mc| {
        let inner = mc.alloc(Box::new(GcRefCell::new(Vec::<u32>::new())));
        let mut by_ref: &Box<GcRefCell<Vec<u32>>> = &inner;
        let through_ref = Write::from_mut(&mut by_ref);
        through_ref.unbox().borrow_mut().push(1); // ERROR: behind a reference
    });
}
