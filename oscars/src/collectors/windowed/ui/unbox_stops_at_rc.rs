// An `Rc` is not projectable: its value may be shared with objects whose
// barriers did not run.
use std::rc::Rc;

use oscars::windowed::{Finalize, GcContext, GcRefCell, Trace, field};

#[derive(Trace, Finalize)]
struct Shared {
    cells: Rc<GcRefCell<Vec<u32>>>,
}

fn main() {
    let ctx = GcContext::default();
    ctx.mutate(|mc| {
        let shared = mc.alloc(Shared {
            cells: Rc::new(GcRefCell::new(Vec::new())),
        });
        let rc = field!(shared.write(), Shared, cells);
        rc.unbox().borrow_mut().push(1); // ERROR: an `Rc`, not a `Box`
    });
}
