// A typed root is branded by its window: it cannot leave it, so no handle
// it gives out is live at a collection.
use oscars::windowed::GcContext;

fn main() {
    let mut ctx = GcContext::default();
    let root = ctx.mutate(|mc| mc.root(mc.alloc(7u32))); // ERROR: the root escapes
    ctx.collect();
    assert_eq!(*root.get(), 7);
}
