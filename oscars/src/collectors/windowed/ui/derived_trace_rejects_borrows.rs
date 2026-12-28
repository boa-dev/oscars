// A derived GC type cannot hold a non-`'static` borrow: a `'static` root
// could keep the object, and trace the borrow, after the borrowed value is
// gone. `&T` and `Cow<'_, T>` are `Trace` only when `'static`.
use std::borrow::Cow;
use std::rc::Rc;

use oscars::windowed::{Finalize, GcContext, Trace};

#[derive(Trace, Finalize)] // ERROR: `r` borrows for less than `'static`
struct Borrows<'a> {
    r: &'a Rc<u64>,
}

#[derive(Trace, Finalize)] // ERROR: as above, through `Cow`
struct BorrowsCow<'a> {
    r: Cow<'a, Rc<u64>>,
}

fn main() {
    let mut ctx = GcContext::new();
    let handles = {
        let local = Box::new(Rc::new(7u64));
        let handles = ctx.mutate(|mc| {
            (
                mc.root_erased(mc.alloc(Borrows { r: &*local })),
                mc.root_erased(mc.alloc(BorrowsCow {
                    r: Cow::Borrowed(&*local),
                })),
            )
        });
        drop(local);
        handles
    };
    ctx.collect();
    drop(handles);
}
