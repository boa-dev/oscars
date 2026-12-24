// `unsize!` is the compiler's coercion: a type that does not implement the
// trait does not coerce.
use oscars::windowed::{Finalize, Gc, GcContext, Trace, unsize};

trait Shape {
    fn area(&self) -> u32;
}

#[derive(Trace, Finalize)]
struct Point(u32);

fn main() {
    let ctx = GcContext::default();
    ctx.mutate(|mc| {
        let _: Gc<'_, dyn Shape> = unsize!(mc.alloc(Point(1)) => dyn Shape); // ERROR: `Point` is not a `Shape`
    });
}
