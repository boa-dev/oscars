// Alone: another collector's same-named types change the expected errors.
#[test]
#[cfg(not(any(miri, feature = "windowed", feature = "null_collector_branded")))]
fn ui() {
    let t = trybuild::TestCases::new();
    t.compile_fail("src/collectors/mark_sweep_branded/tests/ui/*.rs");
}
