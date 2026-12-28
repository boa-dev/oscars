// `unsize!` reaches only the collectors' own coercion. Another type's
// `__unsize`, an `unsafe fn`, must not be callable through it from code
// that denies `unsafe`.
#![deny(unsafe_code)]

mod other_crate {
    pub struct Evil;

    impl Evil {
        /// # Safety
        /// Never call this.
        #[allow(unsafe_code)]
        pub unsafe fn __unsize<U: ?Sized>(self, _coerce: fn(*const u8) -> *const u8) -> u8 {
            0
        }
    }
}

fn main() {
    let _ = oscars::windowed::unsize!(other_crate::Evil => dyn core::any::Any); // ERROR: not a `Gc`
}
