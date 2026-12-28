// A `GcRefCell` in a field of a heap object needs that object's barrier
// too: `field!(env.write(), Env, slots).borrow_mut()`.
use oscars::windowed::{Finalize, GcContext, GcRefCell, Trace};

#[derive(Trace, Finalize)]
struct Env {
    slots: GcRefCell<Vec<u32>>,
}

fn main() {
    let ctx = GcContext::default();
    ctx.mutate(|mc| {
        let env = mc.alloc(Env {
            slots: GcRefCell::new(Vec::new()),
        });
        env.slots.borrow_mut().push(1); // ERROR: no `borrow_mut` without `write()`
    });
}
