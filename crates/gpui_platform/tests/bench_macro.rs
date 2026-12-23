#![cfg(feature = "bench-support")]

mod layout {
    #[gpui::bench]
    pub(super) fn measure(_cx: &mut gpui::BenchAppContext) {}
}

gpui::bench_group!(benches, layout::measure);

#[test]
fn bench_group_accepts_benchmarks_from_a_module() {
    let _: fn() = benches;
}
