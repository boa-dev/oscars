// A `Gc` is branded by its mutation window and must not outlive it.
use oscars::collectors::windowed::{Finalize, GcContext, Trace, Tracer};

struct Leaf(u32);
unsafe impl Trace for Leaf {
    fn trace(&self, _: &mut Tracer<'_>) {}
}
impl Finalize for Leaf {}

fn main() {
    let ctx = GcContext::default();
    let _escaped = ctx.mutate(|mc| mc.alloc(Leaf(1))); // ERROR
}
