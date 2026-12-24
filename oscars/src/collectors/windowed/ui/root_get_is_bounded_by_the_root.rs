// `Root::get` hands out a handle that lives no longer than the root's
// borrow.
use oscars::windowed::GcContext;

fn main() {
    let ctx = GcContext::default();
    ctx.mutate(|mc| {
        let gc = {
            let root = mc.root(mc.alloc(7u32));
            root.get() // ERROR: `root` is dropped while borrowed
        };
        assert_eq!(*gc, 7);
    });
}
