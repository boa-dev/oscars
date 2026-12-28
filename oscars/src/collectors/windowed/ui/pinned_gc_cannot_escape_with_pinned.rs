// The handle `with_pinned` gives is branded by the call: it cannot outlive
// the pin.
use oscars::windowed::GcContext;

fn main() {
    let ctx = GcContext::default();
    ctx.mutate(|mc| {
        let root = mc.root(mc.alloc(7u32));
        let mut escaped = None;
        root.with_pinned(|gc| escaped = Some(gc)); // ERROR: the handle escapes
        assert_eq!(escaped.map(|gc| *gc), Some(7));
    });
}
