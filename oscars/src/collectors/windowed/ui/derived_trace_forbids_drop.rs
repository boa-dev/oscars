// A derived `Trace` type cannot implement `Drop`: a collection drops a dead
// batch in no particular order, so a destructor could read an object that
// was already dropped. Cleanup goes in `Finalize`.
use oscars::windowed::{Finalize, Gc, Trace};

#[derive(Trace, Finalize)]
struct Text(String);

#[derive(Trace, Finalize)]
struct Reader<'gc> {
    other: Gc<'gc, Text>,
}

// ERROR: conflicts with the derive's guard
impl Drop for Reader<'_> {
    fn drop(&mut self) {
        let _ = self.other.0.len();
    }
}

fn main() {}
