// `WeakMap` mutates through `&self`, so its mutation is on `Write<WeakMap>`:
// inserting needs the holding object's barrier.
use oscars::windowed::{GcContext, WeakMap};

fn main() {
    let ctx = GcContext::default();
    ctx.mutate(|mc| {
        let key = mc.alloc(1u32);
        let map = mc.alloc(WeakMap::<u32, u32>::new());
        map.insert(&mc, key, 2); // ERROR: no `insert` without `write()`
    });
}
