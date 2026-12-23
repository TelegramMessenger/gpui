#![cfg(feature = "bench-support")]

#[deny(private_interfaces)]
mod layout {
    use std::fmt;

    struct Case;

    impl fmt::Display for Case {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("case")
        }
    }

    #[gpui::bench]
    pub(super) fn measure(_cx: &mut gpui::BenchAppContext) {}

    #[gpui::bench(inputs = [Case])]
    pub(super) fn measure_with_private_input(_case: &Case, _cx: &mut gpui::BenchAppContext) {}
}

gpui::bench_group!(benches, layout::measure);
gpui::bench_group!(private_input_benches, layout::measure_with_private_input);

#[test]
fn bench_group_accepts_benchmarks_from_a_module() {
    let _: fn() = benches;
}

#[test]
fn bench_macro_keeps_generated_helper_private() {
    let _: fn() = private_input_benches;
}
