// A root made in one window cannot be read through another: `get_in` takes
// a window of the root's own brand.
use oscars::windowed::{Finalize, GcContext, Trace};

#[derive(Trace, Finalize)]
struct Leaf(u32);

fn main() {
    let a = GcContext::default();
    let b = GcContext::default();
    a.mutate(|mc_a| {
        let root = mc_a.root(mc_a.alloc(Leaf(1)));
        b.mutate(|mc_b| {
            let _ = root.get_in(&mc_b); // ERROR: another window's brand
        });
    });
}
