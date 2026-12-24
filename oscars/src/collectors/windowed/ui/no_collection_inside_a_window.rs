// Collection must be impossible inside a mutation window: that invariant is
// what makes every `Gc` live for its whole window, and so removes the need
// for reference counting or root inference.
use oscars::collectors::windowed::{Finalize, GcContext, Trace, Tracer};

struct Leaf(u32);
unsafe impl Trace for Leaf {
    fn trace(&self, _: &mut Tracer<'_>) {}
}
impl Finalize for Leaf {}

fn main() {
    let mut ctx = GcContext::default();
    ctx.mutate(|mc| {
        let _gc = mc.alloc(Leaf(1));
        ctx.collect(); // ERROR: &mut while the window holds &
    });
}
